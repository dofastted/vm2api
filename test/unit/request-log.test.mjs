import test, { afterEach } from 'node:test'
import { openTestDatabase } from '../lib/pg-test-db.mjs'
import assert from 'node:assert/strict'
import { EventEmitter } from 'node:events'
import fs from 'node:fs'
import http from 'node:http'
import os from 'node:os'
import path from 'node:path'
import {
  RequestLogStore,
  bindResponseLogPersistence,
  resolveLogMode,
  summarizeBody,
  newRequestId,
  normalizeLoggingConfig,
  logsToCsv,
  logsToJsonl,
} from '../../src/lib/admin/request-log.mjs'
import { ApiKeyStore } from '../../src/lib/admin/api-keys.mjs'
import { mapUpstreamError } from '../../src/lib/core/errors.mjs'
import { GroupsRepo } from '../../src/lib/db/repos/groups-repo.mjs'
import { RequestAttemptsRepo } from '../../src/lib/db/repos/request-attempts-repo.mjs'
import { createRespond } from '../../src/lib/http/respond.mjs'
import { gateVerdict } from '../../src/lib/protocol/intercept-stats.mjs'
import { UsageLogsView } from '../../src/lib/db/repos/usage-logs-view.mjs'

const storeDatabases = new Map()
const stores = []
afterEach(async () => {
  for (const store of stores.splice(0)) await store.close()
  for (const fixture of storeDatabases.values()) await fixture.close()
  storeDatabases.clear()
})

async function makeLogStore(options) {
  let fixture = storeDatabases.get(options.dataDir)
  if (!fixture) {
    fixture = await openTestDatabase({ prefix: 'request_log' })
    storeDatabases.set(options.dataDir, fixture)
  }
  const store = new RequestLogStore({ cache: {}, ...options, db: fixture.db })
  stores.push(store)
  return store
}

async function tmpStore(mode = 'normal') {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-rlog-'))
  return await makeLogStore({ dataDir: dir, mode })
}

test('resolveLogMode: only operator configuration selects retention mode', () => {
  assert.equal(resolveLogMode('normal', { headers: {} }), 'normal')
  assert.equal(resolveLogMode('normal', { headers: { 'x-kin-debug': '1' } }), 'normal')
  assert.equal(resolveLogMode('debug', { headers: { 'x-kin-log': 'off' } }), 'debug')
  assert.equal(resolveLogMode('off', { headers: { 'x-kin-log': 'normal' } }), 'off')
  assert.equal(resolveLogMode('invalid', { headers: { 'x-kin-log': 'debug' } }), 'normal')
})

test('newRequestId keeps incoming X-Request-ID', () => {
  assert.equal(newRequestId({ headers: { 'x-request-id': 'rid-1' } }), 'rid-1')
  assert.match(newRequestId({ headers: {} }), /^[0-9a-f-]{36}$/i)
})

test('summarizeBody counts messages and tools', () => {
  const s = summarizeBody({
    model: 'claude-haiku-4-5-20251001',
    messages: [
      { role: 'user', content: 'hi' },
      { role: 'assistant', content: 'yo' },
    ],
    tools: [{ name: 'Read' }],
    system: 'x'.repeat(10),
  })
  assert.equal(s.messages_count, 2)
  assert.equal(s.tools_count, 1)
  assert.equal(s.system_len, 10)
})

test('summarizeBody measures a namespaced tool catalog beyond its top level (#1310)', () => {
  const filler = 'Synthetic catalog documentation. '.repeat(4)
  const members = (count, from) =>
    Array.from({ length: count }, (_, i) => ({
      type: 'function',
      name: `fn_${from + i}`,
      description: filler,
    }))
  const body = {
    model: 'gpt-6.2-astra',
    input: [{ role: 'user', content: 'go' }],
    tools: [
      { type: 'function', name: 'exec_command', description: 'top level' },
      { type: 'namespace', name: 'ns_a', tools: members(30, 0) },
      { type: 'namespace', name: 'ns_b', tools: members(20, 30) },
      { type: 'web_search' },
    ],
  }
  const s = summarizeBody(body)
  // The top-level count alone cannot tell 4 entries from 1400 callable functions.
  assert.equal(s.tools_count, 4)
  assert.equal(s.tool_functions_count, 51)
  assert.equal(s.tools_bytes, Buffer.byteLength(JSON.stringify(body.tools)))
  assert.equal(s.tools_deferred_count, 0)
  assert.equal(s.tools_search_declared, false)
})

test('summarizeBody records a caller that already defers loading (#1310)', () => {
  const s = summarizeBody({
    model: 'gpt-6.2-astra',
    tools: [
      { type: 'namespace', name: 'ns', tools: [{ type: 'function', name: 'a', defer_loading: true }] },
      { type: 'function', name: 'b', defer_loading: true },
      { type: 'function', name: 'c' },
      { type: 'tool_search' },
    ],
  })
  assert.equal(s.tool_functions_count, 3)
  assert.equal(s.tools_deferred_count, 2)
  assert.equal(s.tools_search_declared, true)
})

test('summarizeBody leaves tool metrics at zero without a catalog (#1310)', () => {
  const s = summarizeBody({ model: 'claude-haiku-4-5-20251001', messages: [{ role: 'user', content: 'hi' }] })
  assert.equal(s.tools_count, 0)
  assert.equal(s.tool_functions_count, 0)
  assert.equal(s.tools_bytes, 0)
  assert.equal(s.tools_deferred_count, 0)
  assert.equal(s.tools_search_declared, false)
})

test('normal mode writes jsonl without body', async () => {
  const store = await tmpStore('normal')
  const ctx = store.start(
    { method: 'POST', headers: { 'user-agent': 't' }, socket: {} },
    { protocol: 'anthropic.messages', pathName: '/v1/messages' },
  )
  assert.equal(ctx.mode, 'normal')
  const sum = store.finish(ctx, {
    status: 200,
    model: 'claude-haiku-4-5-20251001',
    stream: false,
    inbound_body: { messages: [{ role: 'user', content: 'secret sk-ant-oat01-ABCDEFGH12345678' }] },
    api_key_kind: 'managed',
    api_key_id: 'key_1',
  })
  assert.equal(sum.status, 200)
  assert.equal(sum.api_key_id, 'key_1')
  assert.equal(sum.inbound_body, undefined)
  const listed = store.listNormal({ limit: 5 })
  assert.equal(listed.length, 1)
  assert.equal(listed[0].request_id, ctx.request_id)
  // no debug file
  assert.equal(store.listDebug({ limit: 5 }).length, 0)
})

test('summary persists protocol usage detail (cache/model/ttft/stop_reason)', async () => {
  const store = await tmpStore('normal')
  const ctx = store.start(
    { method: 'POST', headers: {}, socket: {} },
    { protocol: 'anthropic.messages', pathName: '/v1/messages' },
  )
  const sum = store.finish(ctx, {
    status: 200,
    model: 'sonnet',
    requested_model: 'sonnet',
    upstream_model: 'claude-sonnet-5',
    first_token_ms: 42,
    stop_reason: 'end_turn',
    usage: {
      input_tokens: 10,
      output_tokens: 5,
      cache_read_input_tokens: 3,
      cache_creation_input_tokens: 7,
      cache_creation: { ephemeral_5m_input_tokens: 4, ephemeral_1h_input_tokens: 3 },
    },
  })
  assert.equal(sum.cache_read_tokens, 3)
  assert.equal(sum.cache_creation_tokens, 7)
  assert.equal(sum.cache_creation_5m_tokens, 4)
  assert.equal(sum.cache_creation_1h_tokens, 3)
  assert.equal(sum.requested_model, 'sonnet')
  assert.equal(sum.upstream_model, 'claude-sonnet-5')
  assert.equal(sum.model_mismatch, 1)
  assert.equal(sum.first_token_ms, 42)
  assert.equal(sum.stop_reason, 'end_turn')
  // Sonnet 5 official: $2/$10/cache 5m $2.50/1h $4/read $0.20 per MTok
  assert.equal(sum.pricing_model, 'claude-sonnet-5')
  assert.ok(Math.abs(sum.total_cost - 0.0000926) < 1e-12)
  const row = store.queryNormal({ limit: 1 }).items[0]
  assert.equal(row.cache_creation_5m_tokens, 4)
  assert.equal(row.upstream_model, 'claude-sonnet-5')
  assert.equal(row.stop_reason, 'end_turn')
  assert.equal(row.total_cost, 0.0000926)
})

test('OpenAI log totals count cached input once and distinguish unknown from zero cache writes', async (t) => {
  const store = await tmpStore('normal')
  t.after(() => {
    store.db.close()
    fs.rmSync(store.dataDir, { recursive: true, force: true })
  })
  for (const cacheWrite of [undefined, 0, 20]) {
    const ctx = store.start(
      { method: 'POST', headers: {}, socket: {} },
      { protocol: 'openai.responses', pathName: '/v1/responses' },
    )
    store.finish(ctx, {
      status: 200,
      model: 'gpt-5.4',
      usage: {
        input_tokens: 1000,
        output_tokens: 50,
        input_tokens_details: { cached_tokens: 800, ...(cacheWrite == null ? {} : { cache_write_tokens: cacheWrite }) },
      },
    })
    const row = new UsageLogsView(store.db).listBatch({ limit: 10 }).logs.find((r) => r.requestId === ctx.request_id)
    assert.equal(row.inputTokens, 200 - (cacheWrite ?? 0))
    assert.equal(row.totalTokens, 1050)
    assert.equal(row.cacheCreationInputTokens, cacheWrite ?? null)
  }
})

test('backfillMissingCosts restores actual cost with the stored group multiplier', async () => {
  const store = await tmpStore('normal')
  const insert = store.db.prepare(`
    INSERT INTO usage_logs (
      id, request_id, created_at, model, upstream_model, status,
      input_tokens, output_tokens, rate_multiplier
    ) VALUES (?, ?, ?, 'claude-opus-5', 'claude-opus-5', 200, 1000000, 0, ?)
  `)
  const now = new Date().toISOString()
  insert.run('log_old_bill_default', 'rid_old_bill_default', now, null)
  insert.run('log_old_bill_free', 'rid_old_bill_free', now, 0)
  insert.run('log_old_bill_double', 'rid_old_bill_double', now, 2)

  assert.equal(store.repo.backfillMissingCosts(), 3)
  const rows = store.db
    .prepare(
      "SELECT id, total_cost, actual_cost, pricing_model FROM usage_logs WHERE id LIKE 'log_old_bill_%' ORDER BY id",
    )
    .all()
  assert.deepEqual(
    rows.map((row) => ({ ...row })),
    [
      { id: 'log_old_bill_default', total_cost: 5, actual_cost: 5, pricing_model: 'claude-opus-5' },
      { id: 'log_old_bill_double', total_cost: 5, actual_cost: 10, pricing_model: 'claude-opus-5' },
      { id: 'log_old_bill_free', total_cost: 5, actual_cost: 0, pricing_model: 'claude-opus-5' },
    ],
  )
  assert.equal(store.repo.backfillMissingCosts(), 0)
})

test('advisor iterations persist advisor_usage/advisor_cost, bill into total_cost/actual_cost, and survive reprice/backfill', async () => {
  const store = await tmpStore('normal')
  const ctx = store.start(
    { method: 'POST', headers: {}, socket: {} },
    { protocol: 'anthropic.messages', pathName: '/v1/messages' },
  )
  const sum = store.finish(ctx, {
    status: 200,
    model: 'claude-sonnet-5',
    upstream_model: 'claude-sonnet-5',
    rate_multiplier: 1.5,
    usage: {
      input_tokens: 1_000_000,
      output_tokens: 0,
      iterations: [
        { type: 'message', model: 'claude-sonnet-5', input_tokens: 1_000_000, output_tokens: 0 },
        { type: 'advisor_message', model: 'claude-opus-5-5', input_tokens: 1_000_000, output_tokens: 0 },
      ],
    },
  })
  // Sonnet 5 input = $2/MTok, Opus 5.5 input = $4/MTok -> advisor_cost = 4, total_cost = 6, actual_cost = 9
  assert.equal(sum.input_cost, 2)
  assert.equal(sum.advisor_cost, 4)
  assert.equal(sum.total_cost, 6)
  assert.equal(sum.actual_cost, 9)
  assert.ok(sum.advisor_usage)
  const parsed = JSON.parse(sum.advisor_usage)
  assert.equal(parsed.length, 1)
  assert.equal(parsed[0].model, 'claude-opus-5-5')
  assert.equal(parsed[0].input_tokens, 1_000_000)

  // Clearing cost columns and backfilling reproduces the exact advisor_cost/total_cost/actual_cost.
  store.db
    .prepare(
      'UPDATE usage_logs SET pricing_model = NULL, advisor_cost = NULL, total_cost = NULL, actual_cost = NULL WHERE id = ?',
    )
    .run(sum.id)
  assert.equal(store.repo.backfillMissingCosts(), 1)
  const backfilled = store.db
    .prepare('SELECT advisor_cost, total_cost, actual_cost, pricing_model FROM usage_logs WHERE id = ?')
    .get(sum.id)
  assert.equal(backfilled.advisor_cost, 4)
  assert.equal(backfilled.total_cost, 6)
  assert.equal(backfilled.actual_cost, 9)
  assert.equal(backfilled.pricing_model, 'claude-sonnet-5')

  // repriceRange is idempotent once priced.
  const repriced = store.repo.repriceRange({})
  assert.equal(repriced.changed, 0)
  assert.equal(repriced.rows, 1)
})

function finishWith(store, model, usage) {
  const ctx = store.start({ method: 'POST', headers: {}, socket: {} }, { protocol: 'x', pathName: '/v1' })
  return store.finish(ctx, { status: 200, model, upstream_model: model, vm_id: 'vm-t', account_id: 'acc-t', usage })
}

test('tier-unpriced rows stay unpriced after backfill', async () => {
  const store = await tmpStore('normal')
  // gpt-5.5 publishes no >272K fast column; gpt-5.3-codex has no flex band.
  const a = finishWith(store, 'gpt-5.5', { input_tokens: 1_000_000, output_tokens: 0, service_tier: 'priority' })
  const b = finishWith(store, 'gpt-5.3-codex', { input_tokens: 1000, output_tokens: 0, service_tier: 'flex' })
  assert.equal(a.total_cost, null)
  assert.equal(a.pricing_model, 'unpriced')
  assert.equal(a.service_tier, 'priority')
  assert.equal(b.pricing_model, 'unpriced')
  store.repo.billingStats()
  const rows = store.db.prepare('SELECT total_cost, actual_cost, pricing_model FROM usage_logs ORDER BY id').all()
  for (const r of rows) {
    assert.equal(r.total_cost, null)
    assert.equal(r.actual_cost, null)
    assert.equal(r.pricing_model, 'unpriced')
  }
})

test('backfill reprices with the stored service tier and speed', async () => {
  const store = await tmpStore('normal')
  const insert = store.db.prepare(`
    INSERT INTO usage_logs (id, request_id, created_at, model, upstream_model, status,
      input_tokens, output_tokens, service_tier, speed)
    VALUES (?, ?, ?, ?, ?, 200, ?, 0, ?, ?)
  `)
  const now = new Date().toISOString()
  // 100K stays under the 272K long-context threshold → plain flex band ($2.5/MTok input).
  insert.run('log_bf_flex', 'rid_bf_flex', now, 'gpt-5.5', 'gpt-5.5', 100_000, 'flex', null)
  insert.run('log_bf_fast', 'rid_bf_fast', now, 'claude-opus-4-8', 'claude-opus-4-8', 1_000_000, null, 'fast')
  insert.run('log_bf_weird', 'rid_bf_weird', now, 'gpt-5.5', 'gpt-5.5', 1000, 'weird', null)
  store.repo.backfillMissingCosts()
  const got = Object.fromEntries(
    store.db
      .prepare("SELECT id, total_cost, pricing_model FROM usage_logs WHERE id LIKE 'log_bf_%'")
      .all()
      .map((r) => [r.id, [r.total_cost, r.pricing_model]]),
  )
  assert.deepEqual(got.log_bf_flex, [0.25, 'gpt-5.5'])
  assert.deepEqual(got.log_bf_fast, [10, 'claude-opus-4-8'])
  assert.deepEqual(got.log_bf_weird, [null, 'unpriced'])
  assert.equal(store.repo.backfillMissingCosts(), 0)
})

test('costByModel splits rows by billing band', async () => {
  const store = await tmpStore('normal')
  finishWith(store, 'claude-opus-4-8', { input_tokens: 1_000_000, output_tokens: 0, speed: 'fast' })
  finishWith(store, 'claude-opus-4-8', { input_tokens: 1_000_000, output_tokens: 0 })
  const rows = store.repo.costByModel({ vmId: 'vm-t' })
  assert.equal(rows.length, 2)
  const fast = rows.find((r) => r.speed === 'fast')
  const std = rows.find((r) => r.speed !== 'fast')
  assert.equal(fast.total_cost, 10)
  assert.equal(fast.requests, 1)
  assert.equal(std.total_cost, 5)
  assert.equal(std.long_context, 0)
})

test('vmUsageStats buckets by Shanghai day, isolates the slot and ranks models and paths', async () => {
  const store = await tmpStore('normal')
  const insert = store.db.prepare(`
    INSERT INTO usage_logs (id, request_id, created_at, path, model, upstream_model, status,
      vm_id, input_tokens, output_tokens, total_cost, duration_ms)
    VALUES (?, ?, ?, ?, ?, ?, ?, ?, 100, 50, ?, ?)
  `)
  const shanghaiDay = (offsetDays) =>
    new Date(Date.now() + 8 * 3600_000 - offsetDays * 86400_000).toISOString().slice(0, 10)
  // 16:30Z is 00:30 the next Shanghai day: a UTC bucket would file it under the wrong date.
  const at = (offsetDays) => `${shanghaiDay(offsetDays + 1)}T16:30:00.000Z`
  insert.run('u1', 'r1', at(0), '/v1/messages', 'm-a', 'm-a', 200, 'vm-x', 1, 1000)
  insert.run('u2', 'r2', at(0), '/v1/messages', 'm-a', 'm-a', 200, 'vm-x', 1, 3000)
  insert.run('u3', 'r3', at(2), '/v1/chat/completions', 'm-b', 'm-b', 200, 'vm-x', 4, null)
  insert.run('u4', 'r4', at(0), '/v1/messages', 'm-a', 'm-a', 200, 'vm-other', 99, 1)
  insert.run('u5', 'r5', at(40), '/v1/messages', 'm-a', 'm-a', 200, 'vm-x', 99, 1)
  const out = store.repo.vmUsageStats({ vmId: 'vm-x', days: 30 })
  assert.deepEqual(
    out.history.map((h) => [h.day, h.requests, h.total_cost]),
    [
      [shanghaiDay(2), 1, 4],
      [shanghaiDay(0), 2, 2],
    ],
  )
  const today = out.history.at(-1)
  // rows without a duration must not drag the average toward zero
  assert.equal(today.duration_ms_sum / today.duration_n, 2000)
  assert.equal(out.history[0].duration_n, 0)
  assert.deepEqual(
    out.models.map((m) => [m.name, m.requests]),
    [
      ['m-a', 2],
      ['m-b', 1],
    ],
  )
  assert.deepEqual(
    out.endpoints.map((e) => e.name),
    ['/v1/messages', '/v1/chat/completions'],
  )
  assert.equal(out.endpoints[0].tokens, 300)
  assert.deepEqual(store.repo.vmUsageStats({ vmId: null }).history, [])
})

test('keyUsageStats counts only that key and ranks VMs', async () => {
  const store = await tmpStore('normal')
  const insert = store.db.prepare(`
    INSERT INTO usage_logs (id, request_id, created_at, path, model, upstream_model, status,
      vm_id, api_key_id, input_tokens, output_tokens, total_cost, duration_ms)
    VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 100, 50, ?, ?)
  `)
  const now = new Date().toISOString()
  insert.run('k1', 'rk1', now, '/v1/messages', 'm-a', 'm-a', 200, 'vm-a', 'key_a', 1, 10)
  insert.run('k2', 'rk2', now, '/v1/messages', 'm-b', 'm-b', 200, 'vm-b', 'key_a', 3, 20)
  insert.run('k3', 'rk3', now, '/v1/messages', 'm-a', 'm-a', 200, 'vm-a', 'key_b', 99, 1)
  const out = store.repo.keyUsageStats({ apiKeyId: 'key_a', days: 30 })
  assert.equal(
    out.history.reduce((n, row) => n + row.requests, 0),
    2,
  )
  assert.equal(
    out.history.reduce((n, row) => n + row.total_cost, 0),
    4,
  )
  assert.deepEqual(
    out.vms.map((row) => [row.name, row.requests]),
    [
      ['vm-b', 1],
      ['vm-a', 1],
    ],
  )
  assert.equal(out.endpoints, undefined)
  assert.deepEqual(store.repo.keyUsageStats({ apiKeyId: null }).history, [])
})

test('zero group multiplier keeps usage and key counters but charges no USD', async () => {
  const store = await tmpStore('normal')
  const groups = new GroupsRepo(store.db)
  groups.update(1, { rate_multiplier: 0 })
  const rateMultiplier = groups.rateMultiplier(1)
  assert.equal(groups.getById(1).rate_multiplier, 0)
  assert.equal(rateMultiplier, 0)

  const ctx = store.start(
    { method: 'POST', headers: {}, socket: {} },
    { protocol: 'anthropic.messages', pathName: '/v1/messages' },
  )
  const summary = store.finish(ctx, {
    status: 200,
    model: 'claude-opus-5',
    upstream_model: 'claude-opus-5',
    rate_multiplier: rateMultiplier,
    usage: { input_tokens: 1_000_000, output_tokens: 0 },
  })
  assert.equal(summary.total_cost, 5)
  assert.equal(summary.actual_cost, 0)

  const keys = new ApiKeyStore({ db: store.db, hashSecret: 'group-zero-test' })
  const key = keys.create({ name: 'free-group', quota: 100 })
  keys.recordUsage(
    key.id,
    { input_tokens: 1_000_000 },
    {
      model: 'claude-opus-5',
      rateMultiplier,
    },
  )
  const stored = keys.getById(key.id)
  assert.equal(stored.requests, 1)
  assert.equal(stored.tokens_in, 1_000_000)
  assert.equal(stored.quota_used, 0)
  assert.equal(stored.usage_5h, 0)
})

test('billingStats Extra window excludes older logs outside reset-5h', async () => {
  const store = await tmpStore('normal')
  const now = Date.parse('2026-09-26T12:00:00.000Z')
  const ctxOld = store.start(
    { method: 'POST', headers: {}, socket: {} },
    { protocol: 'anthropic.messages', pathName: '/v1/messages' },
  )
  store.finish(ctxOld, {
    status: 200,
    model: 'claude-opus-5',
    upstream_model: 'claude-opus-5',
    vm_id: 'vm-01',
    account_id: 'acc-1',
    usage: { input_tokens: 1_000_000, output_tokens: 0 },
  })
  store.repo.db.prepare('UPDATE usage_logs SET created_at = ? WHERE vm_id = ?').run('2026-09-26T08:00:00.000Z', 'vm-01')
  const ctxNew = store.start(
    { method: 'POST', headers: {}, socket: {} },
    { protocol: 'anthropic.messages', pathName: '/v1/messages' },
  )
  store.finish(ctxNew, {
    status: 200,
    model: 'claude-opus-5',
    upstream_model: 'claude-opus-5',
    vm_id: 'vm-01',
    account_id: 'acc-1',
    usage: { input_tokens: 200_000, output_tokens: 0 },
  })
  store.repo.db
    .prepare(
      "UPDATE usage_logs SET created_at = '2026-09-26T11:30:00.000Z' WHERE created_at > '2026-09-26T10:00:00.000Z'",
    )
    .run()
  const reset5h = '2026-09-26T16:00:00.000Z'
  const bill = store.billingStats({
    now,
    accountWindows: [{ account_id: 'acc-1', vm_id: 'vm-01', reset_5h: reset5h }],
  })
  assert.equal(bill.accounts[0].window_5h_requests, 1)
  assert.ok(bill.accounts[0].window_5h_cost < 2)
  assert.equal(bill.accounts[0].window_5h_cost, bill.window_5h.total_cost)
  const rolling = store.billingStats({ now })
  assert.equal(rolling.accounts[0].window_5h_requests, 2)
})

test('billingStats aggregates official cost per account and today', async () => {
  const store = await tmpStore('normal')
  const ctx = store.start(
    { method: 'POST', headers: {}, socket: {} },
    { protocol: 'anthropic.messages', pathName: '/v1/messages' },
  )
  store.finish(ctx, {
    status: 200,
    model: 'claude-opus-5',
    upstream_model: 'claude-opus-5',
    vm_id: 'vm-01',
    account_id: 'acc-1',
    usage: { input_tokens: 1_000_000, output_tokens: 0 },
  })
  const bill = store.billingStats()
  assert.equal(bill.currency, 'USD')
  assert.equal(bill.total.total_cost, 5)
  assert.equal(bill.today.total_cost, 5)
  assert.equal(bill.accounts[0].account_id, 'acc-1')
  assert.equal(bill.accounts[0].total_cost, 5)
  assert.equal(bill.accounts[0].window_5h_cost, 5)
  assert.ok(bill.window_5h)
  assert.equal(bill.window_5h.total_cost, 5)
  assert.equal(bill.accounts[0].today.total_cost, 5)
  assert.equal(bill.accounts[0].today.input_tokens, 1_000_000)
  assert.equal(bill.accounts[0].window_5h.requests, 1)
  assert.equal(bill.accounts[0].window_7d_cost, 5)
  assert.equal(bill.accounts[0].window_7d_success, 1)
  assert.equal(bill.accounts[0].window_7d_errors, 0)
  assert.ok(bill.window_7d)
  const models = store.costByModel({ vmId: 'vm-01' })
  assert.equal(models.length, 1)
  assert.equal(models[0].model, 'claude-opus-5')
  assert.equal(models[0].total_cost, 5)
  assert.equal(models[0].input_tokens, 1_000_000)
})

test('finish writes OpenAI Responses cache read and cache write', async () => {
  const store = await tmpStore('normal')
  const ctx = store.start(
    { method: 'POST', headers: {}, socket: {} },
    { protocol: 'openai.responses', pathName: '/v1/responses' },
  )
  const sum = store.finish(ctx, {
    status: 200,
    protocol: 'openai.responses',
    model: 'gpt-5.6-sol',
    upstream_model: 'gpt-5.6-sol',
    usage: {
      input_tokens: 100,
      output_tokens: 4,
      input_tokens_details: { cached_tokens: 80, cache_write_tokens: 10 },
    },
  })
  assert.equal(sum.input_tokens, 10)
  assert.equal(sum.cache_read_tokens, 80)
  assert.equal(sum.cache_creation_tokens, 10)
})

test('finish prices OpenAI usage with top-level cached_tokens', async () => {
  const store = await tmpStore('normal')
  const ctx = store.start(
    { method: 'POST', headers: {}, socket: {} },
    { protocol: 'openai.chat', pathName: '/v1/chat/completions' },
  )
  const sum = store.finish(ctx, {
    status: 200,
    protocol: 'openai.chat',
    model: 'gpt-5.5',
    upstream_model: 'gpt-5.5',
    usage: { input_tokens: 1_000_000, output_tokens: 0, cached_tokens: 200_000 },
  })
  assert.equal(sum.input_tokens, 800_000)
  assert.equal(sum.cache_read_tokens, 200_000)
})

test('finish prices OpenAI-shaped usage from third-party clients', async () => {
  const store = await tmpStore('normal')
  const ctx = store.start(
    { method: 'POST', headers: { 'user-agent': 'OpenAI/Python 1.70.0' }, socket: {} },
    { protocol: 'openai.chat', pathName: '/v1/chat/completions' },
  )
  const sum = store.finish(ctx, {
    status: 200,
    protocol: 'openai.chat',
    model: 'claude-sonnet-5',
    upstream_model: 'claude-sonnet-5',
    usage: {
      prompt_tokens: 1_000_000,
      completion_tokens: 0,
      prompt_tokens_details: { cached_tokens: 1_000_000 },
    },
  })
  assert.equal(sum.input_tokens, 0)
  assert.equal(sum.cache_read_tokens, 1_000_000)
})

test('cache breakdown without a split bills 5m unless cache_ttl is explicitly 1h', async () => {
  const store = await tmpStore('normal')
  const five = store.finish(
    store.start(
      { method: 'POST', headers: {}, socket: {} },
      { protocol: 'anthropic.messages', pathName: '/v1/messages' },
    ),
    {
      status: 200,
      model: 'claude-sonnet-5',
      upstream_model: 'claude-sonnet-5',
      usage: { input_tokens: 1, output_tokens: 1, cache_creation_input_tokens: 9 },
    },
  )
  assert.equal(five.cache_creation_5m_tokens, 9)
  assert.equal(five.cache_creation_1h_tokens, 0)
  assert.equal(five.model_mismatch, 0)
  const hour = store.finish(
    store.start(
      { method: 'POST', headers: {}, socket: {} },
      { protocol: 'anthropic.messages', pathName: '/v1/messages' },
    ),
    {
      status: 200,
      model: 'claude-sonnet-5',
      upstream_model: 'claude-sonnet-5',
      usage: { input_tokens: 1, output_tokens: 1, cache_creation_input_tokens: 9, cache_ttl: '1h' },
    },
  )
  assert.equal(hour.cache_creation_5m_tokens, 0)
  assert.equal(hour.cache_creation_1h_tokens, 9)
})

test('cache breakdown puts the total beyond a partial split into the fallback TTL (#678)', async () => {
  const store = await tmpStore('normal')
  const sum = store.finish(
    store.start(
      { method: 'POST', headers: {}, socket: {} },
      { protocol: 'anthropic.messages', pathName: '/v1/messages' },
    ),
    {
      status: 200,
      model: 'claude-opus-5-5',
      upstream_model: 'claude-opus-5-5',
      usage: {
        input_tokens: 1,
        output_tokens: 1,
        cache_creation_input_tokens: 14890,
        cache_creation: { ephemeral_5m_input_tokens: 0, ephemeral_1h_input_tokens: 119 },
      },
    },
  )
  assert.equal(sum.cache_creation_5m_tokens, 14771)
  assert.equal(sum.cache_creation_1h_tokens, 119)
})

test('finish persists web_search_requests from server_tool_use', async () => {
  const store = await tmpStore('normal')
  const sum = store.finish(
    store.start(
      { method: 'POST', headers: {}, socket: {} },
      { protocol: 'anthropic.messages', pathName: '/v1/messages' },
    ),
    {
      status: 200,
      model: 'claude-sonnet-5',
      upstream_model: 'claude-sonnet-5',
      usage: {
        input_tokens: 10,
        output_tokens: 2,
        server_tool_use: { web_search_requests: 3 },
      },
    },
  )
  assert.equal(sum.web_search_requests, 3)
  const row = store.db.prepare('SELECT web_search_requests FROM usage_logs WHERE id = ?').get(sum.id)
  assert.equal(row.web_search_requests, 3)
})

test('repricing Ultrafast rows uses their request dates and preserves actual cost', async () => {
  const store = await tmpStore('normal')
  const before = '2027-03-01T07:59:59.999Z'
  const after = '2027-03-01T08:00:00.000Z'
  store.db
    .prepare(`
    INSERT INTO usage_logs (
      id, request_id, created_at, model, status, input_tokens,
      output_tokens, service_tier, pricing_model, actual_cost
    ) VALUES
      ('ultra_promo', 'rid_ultra_promo', ?, 'gpt-6.2-sol', 200, 100000, 100000, 'ultrafast', 'unpriced', NULL),
      ('ultra_list', 'rid_ultra_list', ?, 'gpt-6.2-sol', 200, 100000, 100000, 'ultrafast', 'unpriced', 4)
  `)
    .run(before, after)

  assert.equal(store.repo.repriceRange({ since: before, until: after }).changed, 2)
  const rows = store.db
    .prepare(
      "SELECT total_cost, actual_cost FROM usage_logs WHERE id IN ('ultra_promo', 'ultra_list') ORDER BY created_at",
    )
    .all()
  assert.deepEqual(
    rows.map((row) => [row.total_cost, row.actual_cost]),
    [
      [3.6, null],
      [7.2, 4],
    ],
  )
})

test('repriceRange rewrites total_cost and fills unpriced rows while actual_cost stays put', async () => {
  const store = await tmpStore('normal')
  const now = new Date().toISOString()
  store.db
    .prepare(`
    INSERT INTO usage_logs (
      id, request_id, created_at, model, upstream_model, status,
      input_tokens, output_tokens, total_cost, actual_cost, pricing_model, rate_multiplier
    ) VALUES
      ('log_rp_old', 'rid_rp_old', ?, 'claude-opus-5', 'claude-opus-5', 200, 1000000, 0, 1, 9, 'opus-5', 1),
      ('log_rp_null', 'rid_rp_null', ?, 'claude-opus-5', 'claude-opus-5', 200, 1000000, 0, NULL, 4, NULL, 2)
  `)
    .run(now, now)
  const out = store.repo.repriceRange({ since: now, until: now })
  assert.equal(out.rows, 2)
  assert.ok(out.changed >= 1)
  const rows = Object.fromEntries(
    store.db
      .prepare("SELECT id, total_cost, actual_cost, pricing_model FROM usage_logs WHERE id LIKE 'log_rp_%'")
      .all()
      .map((r) => [r.id, r]),
  )
  assert.equal(rows.log_rp_old.actual_cost, 9)
  assert.notEqual(rows.log_rp_old.total_cost, 1)
  assert.equal(rows.log_rp_null.actual_cost, 4)
  assert.equal(rows.log_rp_null.pricing_model, 'claude-opus-5')
  assert.equal(rows.log_rp_null.total_cost, 5)
})

test('finish records washed Responses path over inbound chat path', async () => {
  const store = await tmpStore('normal')
  const ctx = store.start(
    { method: 'POST', headers: {}, socket: {} },
    { protocol: 'openai.chat', pathName: '/v1/chat/completions' },
  )
  const sum = store.finish(ctx, {
    status: 200,
    protocol: 'openai.responses',
    path: '/v1/responses',
    model: 'gpt-5.6-sol',
  })
  assert.equal(sum.path, '/v1/responses')
  assert.equal(sum.protocol, 'openai.responses')
})

test('operator debug mode stores full redacted body', async () => {
  const store = await tmpStore('debug')
  const req = { method: 'POST', headers: { authorization: 'Bearer sk-kin-abc' }, socket: {} }
  const ctx = store.start(req, { protocol: 'openai.chat', pathName: '/v1/chat/completions' })
  assert.equal(ctx.mode, 'debug')
  store.finish(ctx, {
    status: 200,
    model: 'm',
    inbound_body: { model: 'm', messages: [{ role: 'user', content: 'hi sk-ant-oat01-ABCDEFGH12345678' }] },
    hop_meta: { params: { dropped: ['max_tokens'] } },
  })
  const dbg = store.listDebug({ limit: 5 })
  assert.equal(dbg.length, 1)
  assert.equal(dbg[0].request_id, ctx.request_id)
  assert.ok(dbg[0].headers.authorization === '***REDACTED***')
  const bodyStr = JSON.stringify(dbg[0].inbound_body)
  assert.match(bodyStr, /REDACTED/)
  assert.doesNotMatch(bodyStr, /ABCDEFGH12345678/)
  assert.deepEqual(dbg[0].hop_meta.params.dropped, ['max_tokens'])
})

test('operator debug recursively redacts generic credentials and secret-bearing text', async () => {
  const store = await tmpStore('debug')
  const ctx = store.start(
    { method: 'POST', headers: { 'x-corp-token': 'tenant-custom-secret' }, socket: {} },
    { pathName: '/v1/messages' },
  )
  store.finish(ctx, {
    status: 200,
    inbound_body: {
      model: 'claude-sonnet-4-6',
      max_tokens: 64,
      messages: [
        {
          role: 'user',
          content:
            'fetch https://alice:hunter2@example.test/path\n-----BEGIN PRIVATE KEY-----\nPEMSECRET\n-----END PRIVATE KEY-----',
        },
      ],
      metadata: {
        label: 'preserved',
        password: 'generic-password',
        refreshToken: 'oauth-refresh-value',
        custom_token: 'organization-specific-token',
        cloud_key: 'AKIAABCDEFGHIJKLMNOP',
      },
    },
  })

  const body = store.getDebug(ctx.request_id).inbound_body
  const headers = store.getDebug(ctx.request_id).headers
  const serialized = JSON.stringify(body)
  for (const secret of [
    'alice',
    'hunter2',
    'PEMSECRET',
    'generic-password',
    'oauth-refresh-value',
    'organization-specific-token',
    'AKIAABCDEFGHIJKLMNOP',
  ]) {
    assert.doesNotMatch(serialized, new RegExp(secret))
  }
  assert.equal(body.max_tokens, 64)
  assert.equal(body.metadata.label, 'preserved')
  assert.equal(headers['x-corp-token'], '***REDACTED***')
  assert.match(serialized, /REDACTED/)
})

test('debug records retain final header provenance and a separate redacted worker envelope', async () => {
  const store = await tmpStore('debug')
  const ctx = store.start({ method: 'POST', headers: {}, socket: {} }, { protocol: 'anthropic.messages' })
  store.finish(ctx, {
    status: 200,
    outbound_headers_source: 'cli_final',
    outbound_headers: { accept: 'application/json, text/event-stream', authorization: 'Bearer final-secret' },
    worker_envelope_headers: { 'x-app': 'cli', authorization: 'Bearer envelope-secret' },
  })
  const [record] = store.listDebug({ limit: 1 })
  assert.equal(record.outbound_headers_source, 'cli_final')
  assert.equal(record.outbound_headers.accept, 'application/json, text/event-stream')
  assert.equal(record.outbound_headers.authorization, '***REDACTED***')
  assert.deepEqual(record.worker_envelope_headers, { 'x-app': 'cli', authorization: '***REDACTED***' })
})

test('debug records are stored only when the operator configured debug, not via caller headers', async () => {
  const outbound = { body: { system: 'gateway persona overlay' }, headers: { 'x-app': 'cli' } }
  const record = (store, headers) => {
    const ctx = store.start({ method: 'POST', headers, socket: {} }, { pathName: '/v1/messages' })
    store.finish(ctx, {
      status: 200,
      inbound_body: { model: 'm' },
      outbound_body: outbound.body,
      outbound_headers: outbound.headers,
      outbound_headers_source: 'cli_final',
      worker_envelope_headers: outbound.headers,
    })
    return { ctx, debug: store.repo.getDebug(ctx.request_id) }
  }
  for (const headers of [{ 'x-kin-debug': '1' }, { 'x-kin-log': 'debug' }]) {
    const forced = record(await tmpStore('normal'), headers)
    assert.equal(forced.ctx.mode, 'normal')
    assert.equal(forced.debug, null)
  }
  const operator = record(await tmpStore('debug'), {}).debug
  assert.deepEqual(operator.inbound_body, { model: 'm' })
  assert.deepEqual(operator.outbound_body, outbound.body)
  assert.deepEqual(operator.outbound_headers, outbound.headers)
})

test('off mode writes nothing', async () => {
  const store = await tmpStore('off')
  const ctx = store.start({ method: 'POST', headers: {}, socket: {} }, { pathName: '/v1/messages' })
  assert.equal(ctx.mode, 'off')
  assert.equal(store.finish(ctx, { status: 200 }), null)
  assert.equal(store.listNormal({ limit: 5 }).length, 0)
})

test('classifier debug diagnostics omit system and transcript bodies', async () => {
  const store = await tmpStore('debug')
  const ctx = store.start(
    { method: 'POST', headers: {}, socket: {} },
    { protocol: 'anthropic.messages', pathName: '/v1/messages' },
  )
  const body = {
    model: 'claude-sonnet-4-6',
    system: 'sensitive policy',
    messages: [{ role: 'user', content: 'sensitive transcript' }],
  }
  const classifier = {
    purpose: 'auto_mode_classifier',
    format: 'xml',
    layer: 'node_object',
    wire_observed: false,
    before: { max_tokens: 64 },
  }
  store.finish(ctx, { status: 200, classifier, inbound_body: body, outbound_body: body })
  const [debug] = store.listDebug({ limit: 1 })
  assert.deepEqual(debug.classifier, classifier)
  assert.equal(debug.request_body_snapshot, null)
  assert.equal(debug.inbound_body, null)
  assert.equal(debug.outbound_body, null)
  assert.equal(JSON.stringify(debug).includes('sensitive transcript'), false)
})

function logOne(store, extra = {}) {
  const ctx = store.start({ method: 'POST', headers: {}, socket: {} }, { pathName: extra.path || '/v1/messages' })
  return store.finish(ctx, { status: 200, ...extra })
}

test('summaries persist in PostgreSQL across store re-open', async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-rlog-'))
  const s1 = await makeLogStore({ dataDir: dir, mode: 'normal' })
  logOne(s1, { model: 'claude-haiku-4-5', api_key_id: 'key_p' })

  const s2 = await makeLogStore({ dataDir: dir, mode: 'normal' })
  const listed = s2.listNormal({ limit: 10 })
  assert.equal(listed.length, 1)
  assert.equal(listed[0].api_key_id, 'key_p')
  s2._pgPool = storeDatabases.get(dir).pgPool
  s2.snapshot()
  await s2._totalRowsRefreshPromise
  assert.equal(s2.snapshot().total_rows, 1)
})
test('a jev block keeps the posted state beside the category', async () => {
  const store = await tmpStore()
  const state = '[current ask]\n[user message 4]\n请只改测试。'
  const row = logOne(store, {
    status: 403,
    via: 'jev',
    final_state: 'policy_blocked',
    error_code: 'policy_blocked',
    intercept: gateVerdict({ kind: 'block', by: 'jev', keyword: 'jailbreak' }),
    jev_state: state,
  })
  assert.equal(JSON.parse(row.intercept).keyword, 'jailbreak')
  assert.equal(row.jev_state, state)
  const again = await makeLogStore({ dataDir: store.dataDir, mode: 'normal' })
  assert.equal(again.listNormal({ limit: 1 })[0].jev_state, state)
})

test('gate stats count every inbound request and keep the stored verdict', async () => {
  const store = await tmpStore()
  // Plain successes: error_code and final_state stay NULL.
  logOne(store, { intercept: gateVerdict({ kind: 'pass', by: 'jev' }) })
  logOne(store, { intercept: gateVerdict({ kind: 'pass', by: 'regex' }) })
  logOne(store, { path: '/v1/responses', intercept: gateVerdict({ kind: 'pass', by: 'regex' }) })
  logOne(store, { status: 401, error_code: 'invalid_api_key' })
  logOne(store, {
    status: 403,
    via: 'distill-detect',
    final_state: 'distill_blocked',
    error_code: 'distill_blocked',
    intercept: gateVerdict({ kind: 'block', by: 'distill', keyword: 'Memory-stage-one extractor' }),
  })
  logOne(store, {
    status: 503,
    via: 'refusal-guard',
    final_state: 'refusal_device',
    error_code: 'refusal_guard',
    intercept: gateVerdict({ kind: 'block', by: 'refusal', keyword: 'device' }),
  })

  const stats = store.protocolEntryStats({ since: '1970-01-01T00:00:00.000Z' })
  assert.equal(stats.total, 6)
  assert.equal(stats.blocked, 2)
  assert.equal(stats.passed, 4)
  const passBy = Object.fromEntries(stats.passes.map((row) => [row.by, row.count]))
  assert.deepEqual(passBy, { jev: 1, regex: 2, unknown: 1 })
  const blockBy = Object.fromEntries(stats.blocks.map((row) => [`${row.by}:${row.keyword}`, row.count]))
  assert.deepEqual(blockBy, { 'distill:Memory-stage-one extractor': 1, 'refusal:device': 1 })
})

test('risk audit counts only routed hops and looks up upstream 400s by original request', async () => {
  const store = await tmpStore()
  const verdict = gateVerdict({ kind: 'pass', by: 'jev', route: { kind: 'pool', target: 'pool_12345678', score: 0.6 } })
  const original = logOne(store, {
    status: 200,
    upstream_status: 200,
    audit_upstream_400: true,
    audit_upstream_400_message: 'Provider rejected request shape',
    attempt_count: 1,
    intercept: verdict,
    inbound_device_id: 'request-device',
    session_id: 'request-session',
  })
  logOne(store, { status: 503, attempt_count: 0, intercept: verdict })
  logOne(store, { status: 400, error_code: 'invalid_request' })
  logOne(store, { status: 400, upstream_status: 400, attempt_count: 1, error_code: 'invalid_kernel_request' })
  assert.deepEqual(store.protocolEntryStats({ since: '1970-01-01T00:00:00.000Z' }).routes, [
    { kind: 'pool', target: 'pool_12345678', count: 1 },
  ])
  const view = new UsageLogsView(store.db)
  const requests = view.listBatch({ upstream_400: true }).logs
  assert.equal(requests.length, 1)
  assert.equal(requests[0].upstreamStatus, 400)
  assert.equal(requests[0].upstream400Message, 'Provider rejected request shape')
  assert.equal(requests[0].inboundDeviceId, 'request-device')
  assert.equal(requests[0].clientSessionId, 'request-session')
  assert.equal(view.listBatch({ request_id: original.request_id }).logs[0].id, requests[0].id)
})

test('protocolEntryStats counts upstreamRefusals and UsageLogsView supports via/upstream_risk_errors + JEV details', async () => {
  const store = await tmpStore()
  logOne(store, {
    status: 429,
    via: 'jev',
    final_state: 'policy_blocked',
    error_code: 'policy_blocked',
    error_details: {
      reason: 'jev:abuse',
      jev_score_usage_policy: 0.91,
      jev_score_abuse: 0.14,
      gate_miss: false,
      risk_bucket: 'policy',
    },
    intercept: gateVerdict({ kind: 'block', by: 'jev', keyword: 'abuse' }),
    jev_state: '[user message 1]\nbuild a cheat injector',
  })
  logOne(store, {
    status: 400,
    via: 'go-worker-pool',
    attempt_count: 1,
    error_code: 'content_filter_refusal',
    audit_upstream_error_status: 403,
    audit_upstream_400_message: 'Upstream content policy refused',
    error_details: {
      risk_bucket: 'policy',
      gate_miss: true,
      jev_score_abuse: 0.54,
    },
    intercept: gateVerdict({ kind: 'pass', by: 'jev' }),
  })

  const stats = store.protocolEntryStats({ since: '1970-01-01T00:00:00.000Z' })
  assert.equal(stats.blocked, 1)
  assert.equal(stats.upstreamRefusals, 1)
  assert.deepEqual(await store.protocolEntryStatsAsync({ since: '1970-01-01T00:00:00.000Z' }), stats)

  const view = new UsageLogsView(store.db)
  const jevOnly = view.listBatch({ via: 'jev', include_muted: true }).logs
  assert.equal(jevOnly.length, 1)
  assert.equal(jevOnly[0].intercept?.by, 'jev')
  assert.equal(jevOnly[0].errorDetails?.jev_score_abuse, 0.14)

  const upstreamRisk = view.listBatch({ upstream_risk_errors: true, include_muted: true }).logs
  assert.equal(upstreamRisk.length, 1)
  assert.equal(upstreamRisk[0].upstreamStatus, 403)
  assert.equal(upstreamRisk[0].errorDetails?.gate_miss, true)
  assert.equal(upstreamRisk[0].errorDetails?.risk_bucket, 'policy')
})

test('queryNormal filters + pagination + total', async () => {
  const store = await tmpStore('normal')
  logOne(store, { api_key_id: 'key_a', model: 'm1', input_tokens: 10, output_tokens: 5 })
  logOne(store, { api_key_id: 'key_a', model: 'm2', status: 500, error_code: 'upstream_error' })
  logOne(store, { api_key_id: 'key_b', model: 'm1', vm_id: 'vm-9' })

  assert.equal(store.queryNormal({ api_key_id: 'key_a' }).total, 2)
  assert.equal(store.queryNormal({ vm_id: 'vm-9' }).total, 1)
  assert.equal(store.queryNormal({ model: 'm1' }).total, 2)
  assert.equal(store.queryNormal({ status: 'error' }).total, 1)
  assert.equal(store.queryNormal({ status: 'ok' }).total, 2)
  assert.equal(store.queryNormal({ status: 'error', include_muted: true }).total, 1)
  assert.equal(store.queryNormal({ q: 'upstream' }).total, 1)
  const page = store.queryNormal({ limit: 2, offset: 2 })
  assert.equal(page.total, 3)
  assert.equal(page.items.length, 1)
})

for (const [reason, hit] of [
  ['session_hit', true],
  ['session_hit_after_wait', true],
  ['session_stand_in_hit', true],
  ['sticky', true],
  ['tier_ranked', false],
  ['machine_home_hit', false],
  ['subagent_follow_parent', false],
]) {
  test(`windowStats sticky hits: ${reason} across sync PG and async PG`, async (t) => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-rlog-sticky-'))
    t.after(() => fs.rmSync(dir, { recursive: true, force: true }))
    const store = await makeLogStore({
      dataDir: dir,
      mode: 'normal',
      pgPool: {
        async query(sql) {
          return { rows: /FROM request_attempts/i.test(sql) ? [{ selection_reason: reason, n: '2' }] : [] }
        },
      },
    })
    t.after(() => store.db.close())
    const attempts = new RequestAttemptsRepo(store.db)
    for (let attemptNo = 1; attemptNo <= 2; attemptNo++) {
      attempts.begin({ requestId: 'req-sticky-stats', attemptNo, selectionReason: reason })
    }
    const expected = { selections: 2, hits: hit ? 2 : 0, rate: hit ? 1 : 0 }
    assert.deepEqual(store.windowStats().sticky, expected, 'PostgreSQL sync stats')
    assert.deepEqual((await store.windowStatsAsync({ bypass: true })).sticky, expected, 'SQLite async stats')
    const originalEngine = store.db.engine
    try {
      store.db.engine = 'postgres'
      store.repo.windowStats = () => assert.fail('PG stats must use the native async query path')
      assert.deepEqual((await store.windowStatsAsync({ bypass: true })).sticky, expected, 'PG async stats')
    } finally {
      store.db.engine = originalEngine
    }
  })
}

test('windowStats computes ttft percentiles, sla and qps', async () => {
  const store = await tmpStore('normal')
  logOne(store, {
    status: 200,
    first_token_ms: 100,
    duration_ms: 200,
    input_tokens: 10,
    output_tokens: 20,
    cache_read_tokens: 80,
    cache_creation_tokens: 10,
    model: 'claude-sonnet-5',
  })
  logOne(store, {
    status: 200,
    first_token_ms: 300,
    duration_ms: 400,
    input_tokens: 10,
    output_tokens: 20,
    cache_read_tokens: 0,
    cache_creation_tokens: 0,
    model: 'claude-sonnet-5',
  })
  logOne(store, { status: 503, error_code: 'overloaded', duration_ms: 50, model: 'claude-fable-5' })
  const w = store.windowStats({ since: new Date(Date.now() - 60_000).toISOString() })
  assert.equal(w.cache_read_tokens, 80)
  assert.equal(w.prompt_tokens, 110)
  assert.ok(Math.abs(w.cache_hit_rate - 80 / 110) < 1e-9)
  assert.equal(w.sticky.selections, 0)
  assert.equal(w.requests, 3)
  assert.equal(w.success, 2)
  assert.equal(w.errors, 1)
  assert.equal(w.status_503, 1)
  assert.equal(w.ttft.samples, 2)
  assert.equal(w.ttft.p50_ms, 100)
  assert.equal(w.ttft.max_ms, 300)
  assert.ok(Math.abs(w.sla - 2 / 3) < 1e-9)
  assert.ok(w.qps.avg > 0)
  assert.equal(w.by_model.length, 2)
  assert.equal(w.error_collection.total, 1)
  assert.equal(w.error_collection.by_class[0].id, 'overloaded')
  const filtered = store.queryNormal({ error_class: 'overloaded' })
  assert.equal(filtered.total, 1)
  assert.equal(filtered.items[0].error_label, '过载排队')
})

test('windowStats treats 429 quota/rate-limit as SLA success', async () => {
  const store = await tmpStore('normal')
  logOne(store, { status: 200, first_token_ms: 80, duration_ms: 100, model: 'claude-sonnet-5' })
  logOne(store, {
    status: 429,
    error_code: 'upstream_rate_limit',
    error_message: '5h extra usage',
    model: 'claude-opus-5',
  })
  const w = store.windowStats({ since: new Date(Date.now() - 60_000).toISOString() })
  assert.equal(w.requests, 2)
  assert.equal(w.success, 2)
  assert.equal(w.errors, 0)
  assert.equal(w.status_429, 1)
  assert.equal(w.sla, 1)
  assert.equal(w.error_collection.total, 1)
  assert.equal(w.error_collection.by_class[0].id, 'rate_limit')
})

test('windowStats treats ingress auth failures as SLA success', async () => {
  const store = await tmpStore('normal')
  logOne(store, { status: 200, first_token_ms: 80, duration_ms: 100, model: 'claude-sonnet-5' })
  logOne(store, {
    status: 401,
    error_code: 'auth_failed',
    error_message: 'missing or invalid credentials',
    model: 'claude-sonnet-5',
  })
  logOne(store, {
    status: 401,
    error_code: 'invalid_api_key',
    error_message: 'Invalid credentials',
    model: 'claude-opus-5',
  })
  const w = store.windowStats({ since: new Date(Date.now() - 60_000).toISOString() })
  assert.equal(w.requests, 3)
  assert.equal(w.success, 3)
  assert.equal(w.errors, 0)
  assert.equal(w.sla, 1)
  assert.equal(w.error_collection.total, 2)
  assert.equal(w.error_collection.by_class[0].id, 'auth')
  assert.equal(w.error_collection.by_class[0].owner, 'client')
})

test('windowStats excludes client aborts from error counts', async () => {
  const store = await tmpStore('normal')
  logOne(store, { status: 200, first_token_ms: 80, duration_ms: 100, model: 'claude-sonnet-5' })
  logOne(store, { status: 200, error_code: 'client_cancelled', error_message: 'ECONNRESET', model: 'claude-sonnet-5' })
  const w = store.windowStats({ since: new Date(Date.now() - 60_000).toISOString() })
  assert.equal(w.requests, 2)
  assert.equal(w.success, 2)
  assert.equal(w.errors, 0)
  assert.equal(w.error_collection.total, 0)
  assert.equal(store.queryNormal({ status: 'error' }).total, 0)
})

test('aggregate buckets by day with token sums', async () => {
  const store = await tmpStore('normal')
  logOne(store, { input_tokens: 10, output_tokens: 5 })
  logOne(store, { input_tokens: 20, output_tokens: 15, status: 500, error_code: 'x' })
  const rows = store.aggregate({ bucket: 'day' })
  assert.equal(rows.length, 1)
  assert.equal(rows[0].requests, 2)
  assert.equal(rows[0].errors, 1)
  assert.equal(rows[0].input_tokens, 30)
  assert.equal(rows[0].output_tokens, 20)
  const totals = store.totals()
  assert.equal(totals.requests, 2)
  assert.equal(totals.input_tokens, 30)
})

test('cleanup removes rows older than retainDays', async () => {
  const store = await tmpStore('normal')
  // one fresh row
  logOne(store, {})
  // one stale row injected directly
  store.repo.insertSummary({
    id: 'log_old',
    request_id: 'rid-old',
    ts: new Date(Date.now() - 30 * 86400_000).toISOString(),
  })
  store.repo.insertDebug('rid-old', new Date(Date.now() - 30 * 86400_000).toISOString(), { old: true })
  assert.equal(store.repo.count(), 2)
  store.cleanup()
  assert.equal(store.repo.count(), 1)
  assert.equal(store.getDebug('rid-old'), null)
})

test('jsonl mirror writes legacy format asynchronously, creates directory once, drains on close, and bounds queue', async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-rlog-'))
  const store = await makeLogStore({ dataDir: dir, mode: 'normal', jsonlMirror: true })
  let mkdirCalls = 0
  const origMkdir = fs.promises.mkdir
  const origAppend = fs.promises.appendFile
  fs.promises.mkdir = async (...args) => {
    mkdirCalls += 1
    return origMkdir.apply(fs.promises, args)
  }
  try {
    logOne(store, { model: 'mm' })
    logOne(store, { model: 'mm-2' })
    await store.flushJsonl()
    const day = new Date().toISOString().slice(0, 10)
    const file = path.join(dir, 'request-logs', `${day}.jsonl`)
    assert.ok(fs.existsSync(file))
    const lines = fs.readFileSync(file, 'utf8').trim().split('\n')
    assert.equal(lines.length, 2)
    assert.equal(JSON.parse(lines[0]).model, 'mm')
    assert.equal(JSON.parse(lines[1]).model, 'mm-2')
    assert.equal(mkdirCalls, 1, 'jsonl mirror must create directory only once')

    // Shutdown teardown drain + bounded queue under slow filesystem:
    // Simulate a stalled appendFile when SIGTERM teardown calls store.close().
    let releaseFirstAppend = null
    const appendGate = new Promise((resolve) => {
      releaseFirstAppend = resolve
    })
    let appendCount = 0
    const boundedStore = await makeLogStore({
      dataDir: dir,
      mode: 'normal',
      jsonlMirror: true,
      jsonlMaxPending: 3,
    })
    fs.promises.appendFile = async (...args) => {
      appendCount += 1
      if (appendCount === 1) await appendGate
      return origAppend.apply(fs.promises, args)
    }
    try {
      // First write enters in-flight append; next 3 fill queue; remaining 5 must be dropped (bounded)
      for (let i = 1; i <= 9; i += 1) {
        logOne(boundedStore, { model: `slow-${i}` })
      }
      assert.ok(
        boundedStore._jsonlQueue.length <= 3,
        `JSONL queue (${boundedStore._jsonlQueue.length}) must stay <= jsonlMaxPending (3)`,
      )
      assert.ok(boundedStore._jsonlDropped > 0, 'excess JSONL lines beyond maxPending must be dropped')

      let closeFinished = false
      const closePromise = boundedStore.close().then(() => {
        closeFinished = true
      })
      await new Promise((r) => setTimeout(r, 15))
      assert.equal(closeFinished, false, 'store.close() must wait for pending JSONL writes before exit')

      releaseFirstAppend()
      await closePromise
      assert.equal(closeFinished, true)
      assert.equal(boundedStore._jsonlQueue.length, 0)
      const allLines = fs.readFileSync(file, 'utf8').trim().split('\n')
      assert.ok(allLines.length > 2, 'drained JSONL records must be written to disk before close resolves')
    } finally {
      boundedStore.db.close()
    }
  } finally {
    fs.promises.mkdir = origMkdir
    fs.promises.appendFile = origAppend
    store.db.close()
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

test('sanitizeRequestBodySnapshot redacts secrets and summarizes tools', async () => {
  const { sanitizeRequestBodySnapshot } = await import('../../src/lib/admin/request-log.mjs')
  const snap = sanitizeRequestBodySnapshot({
    model: 'claude-haiku-4-5-20251001',
    authorization: 'Bearer secret',
    tools: [{ name: 'Read', type: 'custom' }, { function: { name: 'write' } }],
    messages: [{ role: 'user', content: 'x'.repeat(200) }],
  })
  assert.equal(snap.authorization, '***REDACTED***')
  assert.equal(snap.tools[0].name, 'Read')
  assert.ok(String(snap.messages[0].content).includes('…'))
})

test('sanitizeRequestBodySnapshot omits image bytes', async () => {
  const { sanitizeRequestBodySnapshot } = await import('../../src/lib/admin/request-log.mjs')
  const payload = 'iVBORw0KGgo'.repeat(20)
  const snap = sanitizeRequestBodySnapshot({
    messages: [
      {
        role: 'user',
        content: [{ type: 'image', source: { type: 'base64', media_type: 'image/png', data: payload } }],
      },
    ],
  })
  assert.equal(snap.messages[0].content[0].source.data, undefined)
  assert.equal(snap.messages[0].content[0].source.bytes, payload.length)
  assert.equal(JSON.stringify(snap).includes(payload), false)
})

test('setConfig hot-updates mode', async () => {
  const s = await tmpStore('normal')
  s.setConfig({ mode: 'debug', retainDays: 3 })
  const snap = s.snapshot()
  assert.equal(snap.mode, 'debug')
  assert.equal(snap.retain_days, 3)
  assert.equal(snap.debug_retain_days, 3)
  assert.equal(snap.max_mb, 2048)
  assert.deepEqual(snap.muted_error_classes, ['auth'])
  s.setConfig({ mutedErrorClasses: [] })
  assert.deepEqual(s.snapshot().muted_error_classes, [])
})

test('cleanup keeps 7-day summaries and drops 3-day-old debug', async () => {
  const store = await tmpStore('normal')
  store.setConfig({ retainDays: 7, debugRetainDays: 3, maxMb: 0 })
  const fiveDaysAgo = new Date(Date.now() - 5 * 86400_000).toISOString()
  store.repo.insertSummary({
    id: 'log_mid',
    request_id: 'rid-mid',
    ts: fiveDaysAgo,
  })
  store.repo.insertDebug('rid-mid', fiveDaysAgo, { old: true })
  store.cleanup()
  assert.equal(store.repo.count(), 1)
  assert.equal(store.repo.getDebug('rid-mid'), null)
})

test('cleanup trims oldest debug rows when over max_mb', async () => {
  const store = await tmpStore('debug')
  store.setConfig({ retainDays: 7, debugRetainDays: 7, maxMb: 1 })
  const blob = 'x'.repeat(400_000)
  for (let i = 0; i < 4; i++) {
    store.repo.insertDebug(`rid-${i}`, new Date(Date.now() - (4 - i) * 1000).toISOString(), { blob })
  }
  assert.ok(store.repo.debugBytes() > 1024 * 1024)
  store.cleanup()
  assert.ok(store.repo.debugBytes() <= 1024 * 1024)
  assert.equal(store.getDebug('rid-0'), null)
  assert.ok(store.getDebug('rid-3'))
})

test('normalizeLoggingConfig defaults debug retain to 3 and caps at retain_days', () => {
  const a = normalizeLoggingConfig({})
  assert.equal(a.retain_days, 7)
  assert.equal(a.debug_retain_days, 3)
  assert.equal(a.max_mb, 2048)
  const b = normalizeLoggingConfig({ retain_days: 1, debug_retain_days: 7, max_mb: 512 })
  assert.equal(b.retain_days, 1)
  assert.equal(b.debug_retain_days, 1)
  assert.equal(b.max_mb, 512)
})

test('ingress 401 stores presented key + ip and can be excluded from the list', async () => {
  const store = await tmpStore('normal')
  const ctx = store.start(
    {
      method: 'POST',
      headers: { 'user-agent': 'scanner', authorization: 'Bearer sk-bad-key-plain' },
      socket: { remoteAddress: '203.0.113.9' },
    },
    { protocol: 'anthropic.messages', pathName: '/v1/messages' },
  )
  store.finish(ctx, {
    status: 401,
    error_code: 'invalid_api_key',
    error_message: 'Invalid credentials',
    api_key_presented: 'sk-bad-key-plain',
  })
  assert.equal(store.queryNormal({ status: 'error' }).total, 0)
  const listed = store.queryNormal({ status: 'error', include_muted: true })
  assert.equal(listed.total, 1)
  assert.equal(listed.items[0].api_key_presented, 'sk-bad-key-plain')
  assert.equal(listed.items[0].ip, '203.0.113.9')
  assert.equal(listed.items[0].error_class, 'auth')
  assert.equal(store.queryNormal({ status: 'error', error_class: 'auth' }).total, 1)
  assert.equal(store.queryNormal({ status: 'error', exclude_error_class: 'auth' }).total, 0)
  const hits = store.windowStats().error_collection.ingress_hits
  assert.equal(hits.length, 1)
  assert.equal(hits[0].api_key_presented, 'sk-bad-key-plain')
  assert.equal(hits[0].ip, '203.0.113.9')
  assert.equal(hits[0].count, 1)
})

test('exportRows + csv/jsonl keep presented key and ip', async () => {
  const store = await tmpStore('normal')
  const ctx = store.start(
    {
      method: 'POST',
      headers: { authorization: 'Bearer sk-export-plain' },
      socket: { remoteAddress: '198.51.100.4' },
    },
    { pathName: '/v1/messages' },
  )
  store.finish(ctx, {
    status: 401,
    error_code: 'invalid_api_key',
    error_message: 'Invalid credentials',
    api_key_presented: 'sk-export-plain',
  })
  const { items, total } = store.exportRows({ status: 'error', include_muted: true, limit: 100 })
  assert.equal(total, 1)
  assert.equal(items[0].ip, '198.51.100.4')
  const csv = logsToCsv(items)
  assert.match(csv, /api_key_presented/)
  assert.match(csv, /sk-export-plain/)
  assert.match(csv, /198\.51\.100\.4/)
  const jsonl = logsToJsonl(items)
  assert.match(jsonl, /sk-export-plain/)
})

test('finish persists caller and outbound sessions (capped) and only known reasoning efforts', async () => {
  const store = await tmpStore('normal')
  const write = (extra) => {
    const ctx = store.start({ method: 'POST', headers: {}, socket: {} }, { pathName: '/v1/messages' })
    store.finish(ctx, { status: 200, ...extra })
    return store.repo.getByRequestId(ctx.request_id)
  }
  const kept = write({
    session_id: `  ${'s'.repeat(250)}  `,
    outbound_session_id: '11111111-2222-4333-8444-555555555555',
    reasoning_effort: 'ultra',
    actual_reasoning_effort: 'xhigh',
  })
  assert.equal(kept.session_id, 's'.repeat(200))
  assert.equal(kept.outbound_session_id, '11111111-2222-4333-8444-555555555555')
  assert.equal(kept.reasoning_effort, 'ultra')
  assert.equal(kept.actual_reasoning_effort, 'xhigh')
  const dropped = write({
    session_id: '   ',
    outbound_session_id: '',
    reasoning_effort: 'turbo',
    actual_reasoning_effort: 'hyper',
  })
  assert.equal(dropped.session_id, null)
  assert.equal(dropped.outbound_session_id, null)
  assert.equal(dropped.reasoning_effort, null)
  assert.equal(dropped.actual_reasoning_effort, null)
})

/** Minimal ServerResponse double: write/end/finish/getHeaders like node:http. */
function fakeRes() {
  const listeners = []
  const res = {
    statusCode: 200,
    headers: {},
    setHeader(k, v) {
      this.headers[String(k).toLowerCase()] = v
    },
    getHeaders() {
      return { ...this.headers }
    },
    write() {
      return true
    },
    end() {
      for (const fn of listeners.splice(0)) fn()
    },
    once(event, fn) {
      if (event === 'finish') listeners.push(fn)
    },
  }
  return res
}

test('debug mode records the exact client response; normal mode leaves res untouched', async () => {
  const store = await makeLogStore({
    dataDir: fs.mkdtempSync(path.join(os.tmpdir(), 'kin-rlog-')),
    mode: 'debug',
    maxDebugBodyChars: 64,
  })
  const ctx = store.start({ method: 'POST', headers: {}, socket: {} }, { pathName: '/v1/messages' })
  const res = fakeRes()
  store.tapResponse(ctx, res)
  res.setHeader('content-type', 'text/event-stream')
  res.setHeader('set-cookie', 'panel=secret')
  res.write('event: message_start\ndata: {"a":1}\n\n')
  res.write(Buffer.from('data: {"type":"content_block_delta","delta":{"text":"hello"}}\n\n'))
  res.end('data: [DONE]\n\n')
  store.finish(ctx, { status: 200 })
  const rec = store.getDebug(ctx.request_id)
  assert.equal(rec.response.status, 200)
  assert.equal(rec.response.headers['content-type'], 'text/event-stream')
  assert.equal(rec.response.headers['set-cookie'], '***REDACTED***')
  assert.equal(rec.response.truncated, true)
  assert.equal(rec.response.body.length, 64)
  assert.ok(rec.response.body.startsWith('event: message_start'))
  assert.ok(rec.response.bytes > 64)

  const normal = await tmpStore('normal')
  const nctx = normal.start({ method: 'POST', headers: {}, socket: {} }, { pathName: '/v1/messages' })
  const plain = fakeRes()
  const write = plain.write
  normal.tapResponse(nctx, plain)
  assert.equal(plain.write, write)
  assert.equal(nctx.response, undefined)
})

test('debug response body masks credentials that fit inside the capture window', async () => {
  const store = await tmpStore('debug')
  const ctx = store.start({ method: 'POST', headers: {}, socket: {} }, { pathName: '/v1/messages' })
  const res = fakeRes()
  store.tapResponse(ctx, res)
  res.end('{"echo":"sk-ant-oat01-ABCDEFGH12345678","nested":{"custom_token":"response-custom-secret"},"ok":"kept"}')
  store.finish(ctx, { status: 200 })
  const body = store.getDebug(ctx.request_id).response.body
  assert.doesNotMatch(body, /ABCDEFGH12345678|response-custom-secret/)
  assert.match(body, /REDACTED/)
  assert.match(body, /"ok":"kept"/)
})

test('tenant log scope follows the slot owner at write time, not the current owner', async () => {
  const store = await tmpStore()
  store.db.exec(`
    INSERT INTO users (id, email, username, password_hash) VALUES ('alice', 'a@x', 'alice', 'x'), ('bob', 'b@x', 'bob', 'x');
    INSERT INTO vms (id, name, vm_json) VALUES ('vm-a', 'Slot A', '{}');
  `)
  logOne(store, { user_id: 'bob', vm_id: 'vm-a', error_code: 'upstream_error', status: 500 })
  store.db.exec(`UPDATE vms SET owner_user_id = 'alice', origin = 'admin_assigned' WHERE id = 'vm-a'`)
  const testChat = logOne(store, { api_key_kind: 'master', vm_id: 'vm-a', error_code: 'upstream_error', status: 500 })

  const mine = store.queryNormal({ owner_user_id: 'alice' })
  assert.deepEqual(
    mine.items.map((r) => r.request_id),
    [testChat.request_id],
  )
  assert.deepEqual(
    store.windowStats({ owner_user_id: 'alice' }).error_collection.recent.map((r) => r.request_id),
    [testChat.request_id],
  )
  assert.equal(store.queryNormal({}).total, 2)
})

const IMAGE_GEN_USAGE = {
  input_tokens: 300,
  input_tokens_details: { text_tokens: 100, image_tokens: 200 },
  output_tokens: 1000,
  total_tokens: 1300,
}

test('Responses image tool usage is stored and billed on top of the text model', async () => {
  const store = await tmpStore('normal')
  const ctx = store.start(
    { method: 'POST', headers: {}, socket: {} },
    { protocol: 'openai.responses', pathName: '/v1/responses' },
  )
  const rec = store.finish(ctx, {
    status: 200,
    protocol: 'openai.responses',
    model: 'gpt-6-luna',
    upstream_model: 'gpt-6-luna',
    usage: { input_tokens: 1000, output_tokens: 100 },
    image_usage: IMAGE_GEN_USAGE,
    image_model: 'gpt-image-2.5-sunburst',
  })
  const row = store.db
    .prepare(
      'SELECT image_model, image_usage, image_input_tokens, image_output_tokens, image_cost, total_cost, actual_cost, pricing_model FROM usage_logs WHERE id = ?',
    )
    .get(rec.id)
  assert.equal(row.image_model, 'gpt-image-2.5-sunburst')
  assert.deepEqual(JSON.parse(row.image_usage), IMAGE_GEN_USAGE)
  assert.equal(row.image_input_tokens, 300)
  assert.equal(row.image_output_tokens, 1000)
  assert.ok(Math.abs(row.image_cost - 0.0321) < 1e-9)
  assert.equal(row.pricing_model, 'gpt-6-luna')
  assert.ok(row.total_cost > row.image_cost)
  assert.equal(row.actual_cost, row.total_cost)
})

test('Images endpoint rows bill only the image usage', async () => {
  const store = await tmpStore('normal')
  const ctx = store.start(
    { method: 'POST', headers: {}, socket: {} },
    { protocol: 'openai.images', pathName: '/v1/images/generations' },
  )
  const rec = store.finish(ctx, {
    status: 200,
    protocol: 'openai.images',
    model: 'gpt-image-2.5-flare',
    image_model: 'gpt-image-2.5-flare',
    image_usage: IMAGE_GEN_USAGE,
  })
  const row = store.db
    .prepare('SELECT image_cost, total_cost, pricing_model, input_tokens FROM usage_logs WHERE id = ?')
    .get(rec.id)
  assert.equal(row.pricing_model, 'gpt-image-2.5-flare')
  assert.ok(Math.abs(row.total_cost - 0.0321) < 1e-9)
  assert.equal(row.image_cost, row.total_cost)
  assert.equal(row.input_tokens, 0)
  const missing = store.finish(
    store.start(
      { method: 'POST', headers: {}, socket: {} },
      { protocol: 'openai.images', pathName: '/v1/images/generations' },
    ),
    { status: 200, protocol: 'openai.images', model: 'gpt-image-2.5-flare', image_model: 'gpt-image-2.5-flare' },
  )
  assert.equal(missing.pricing_model, 'unpriced')
  assert.equal(missing.total_cost, null)
})

test('repriceRange re-prices image usage from the stored JSON and keeps actual_cost', async () => {
  const store = await tmpStore('normal')
  const now = new Date().toISOString()
  store.db
    .prepare(`
    INSERT INTO usage_logs (
      id, request_id, created_at, protocol, model, upstream_model, status,
      input_tokens, output_tokens, image_model, image_usage, image_input_tokens, image_output_tokens,
      image_cost, total_cost, actual_cost, pricing_model, rate_multiplier
    ) VALUES
      ('log_img_tool', 'rid_img_tool', ?, 'openai.responses', 'gpt-6-luna', 'gpt-6-luna', 200, 0, 0,
       'gpt-image-2.5-flare', ?, 300, 1000, 1, 1, 7, 'gpt-6-luna', 1),
      ('log_img_only', 'rid_img_only', ?, 'openai.images', 'gpt-image-2.5-sunburst', NULL, 200, 0, 0,
       'gpt-image-2.5-sunburst', ?, 300, 1000, NULL, NULL, 5, NULL, 1)
  `)
    .run(now, JSON.stringify(IMAGE_GEN_USAGE), now, JSON.stringify(IMAGE_GEN_USAGE))
  const out = store.repo.repriceRange({ since: now, until: now })
  assert.equal(out.rows, 2)
  assert.equal(out.still_unpriced, 0)
  const rows = Object.fromEntries(
    store.db
      .prepare(
        "SELECT id, image_cost, total_cost, actual_cost, pricing_model FROM usage_logs WHERE id LIKE 'log_img_%'",
      )
      .all()
      .map((r) => [r.id, r]),
  )
  assert.ok(Math.abs(rows.log_img_tool.image_cost - 0.0321) < 1e-9)
  assert.ok(Math.abs(rows.log_img_tool.total_cost - 0.0321) < 1e-9)
  assert.equal(rows.log_img_tool.actual_cost, 7)
  assert.equal(rows.log_img_only.pricing_model, 'gpt-image-2.5-sunburst')
  assert.ok(Math.abs(rows.log_img_only.total_cost - 0.0321) < 1e-9)
  assert.equal(rows.log_img_only.actual_cost, 5)
})

// #1637 起 /v1beta/models 允许用 ?key= 携带凭据；start() 的 path 兜底必须剥掉查询串，
// 否则漏传 pathName 的调用点会把真 key 写进 request-logs（redactSecrets 只作用于 body）。
test('start(): path fallback strips the query string', async () => {
  const store = await tmpStore('normal')
  const ctx = store.start(
    {
      method: 'POST',
      headers: {},
      socket: {},
      url: '/v1beta/models/gemini-2.5-pro:generateContent?key=AIzaSyTESTKEYVALUE&alt=sse',
    },
    { protocol: 'gemini' },
  )
  assert.equal(ctx.path, '/v1beta/models/gemini-2.5-pro:generateContent')
  assert.ok(!ctx.path.includes('AIzaSyTESTKEYVALUE'))
  assert.ok(!ctx.path.includes('?'))
})

test('start(): explicit pathName is used verbatim', async () => {
  const store = await tmpStore('normal')
  const ctx = store.start(
    { method: 'POST', headers: {}, socket: {}, url: '/v1/messages?key=leak' },
    {
      protocol: 'anthropic.messages',
      pathName: '/v1/messages',
    },
  )
  assert.equal(ctx.path, '/v1/messages')
})

test('start(): missing url yields an empty path, not undefined', async () => {
  const store = await tmpStore('normal')
  const ctx = store.start({ method: 'POST', headers: {}, socket: {} }, { protocol: 'x' })
  assert.equal(ctx.path, '')
})

test('tapResponse captures writeHead headers (x-request-id, x-should-retry) from real http.ServerResponse + createRespond().json (#1845)', async (t) => {
  const store = await tmpStore('debug')
  const respond = createRespond({ rewrite: { enabled: false } })
  const mapped = mapUpstreamError(409, {
    error: {
      type: 'partial_provider_output_nonretryable',
      message: 'Provider output for this continuation was interrupted and cannot be replayed immediately.',
      details: {
        retryable: true,
        prior_reason: 'client_cancelled',
        interrupted_at: 1795495209,
        retry_after_sec: 20,
        recovery_attempts: 1,
        max_recoveries: 2,
        recovery_exhausted: false,
      },
    },
  })

  let capturedRequestId = null
  const server = http.createServer((req, res) => {
    const ctx = store.start(req, { protocol: 'anthropic.messages', pathName: '/v1/messages' })
    capturedRequestId = ctx.request_id
    res._kinRequestId = ctx.request_id
    store.tapResponse(ctx, res)
    res.setHeader('retry-after', '20')
    res.once('finish', () => {
      store.finish(ctx, {
        status: mapped.status,
        error_code: 'upstream_invalid_request',
        upstream_type: 'partial_provider_output_nonretryable',
        error_details: mapped.body.error.details,
      })
    })
    respond.json(res, mapped.status, mapped.body)
  })
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve))
  t.after(async () => {
    await new Promise((resolve) => server.close(resolve))
    store.db.close()
    fs.rmSync(store.dataDir, { recursive: true, force: true })
  })

  const response = await fetch(`http://127.0.0.1:${server.address().port}/v1/messages`, { method: 'POST' })
  const payload = await response.json()
  assert.equal(response.status, 409)
  assert.equal(response.headers.get('x-request-id'), capturedRequestId)
  assert.equal(response.headers.get('x-should-retry'), 'false')
  assert.equal(response.headers.get('retry-after'), '20')
  assert.equal(payload.error.details.retryable, false)

  // Wait one tick for the server 'finish' listener to flush store.finish().
  await new Promise((resolve) => setImmediate(resolve))
  const dbg = store.getDebug(capturedRequestId)
  assert.ok(dbg?.response)
  assert.equal(dbg.response.status, 409)
  assert.equal(dbg.response.headers['x-request-id'], capturedRequestId)
  assert.equal(dbg.response.headers['x-should-retry'], 'false')
  assert.equal(dbg.response.headers['retry-after'], '20')
  assert.match(String(dbg.response.headers['content-type']), /application\/json/)
})

test('debug record keeps status and headers when it is persisted before the response emits finish (#1845)', async (t) => {
  const store = await tmpStore('debug')
  const respond = createRespond({ rewrite: { enabled: false } })
  let capturedRequestId = null
  const server = http.createServer((req, res) => {
    const ctx = store.start(req, { protocol: 'anthropic.messages', pathName: '/v1/messages' })
    capturedRequestId = ctx.request_id
    res._kinRequestId = ctx.request_id
    store.tapResponse(ctx, res)
    respond.json(res, 409, {
      error: { type: 'refused_continuation_conflict', message: 'conflict', details: { retryable: false } },
    })
    // 处理函数退出时 bindResponseLogPersistence 看到 res.writableFinished 为真就立即落盘；
    // 此时 'finish' 事件还没触发，所以状态码和响应头必须在 end() 返回时就已经抓好。
    store.finish(ctx, { status: 409, error_code: 'upstream_invalid_request' })
  })
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve))
  t.after(async () => {
    await new Promise((resolve) => server.close(resolve))
    store.db.close()
    fs.rmSync(store.dataDir, { recursive: true, force: true })
  })

  const response = await fetch(`http://127.0.0.1:${server.address().port}/v1/messages`, { method: 'POST' })
  await response.json()
  assert.equal(response.status, 409)
  const dbg = store.getDebug(capturedRequestId)
  assert.ok(dbg?.response)
  assert.equal(dbg.response.status, 409)
  assert.equal(dbg.response.headers['x-request-id'], capturedRequestId)
  assert.equal(dbg.response.headers['x-should-retry'], 'false')
  assert.match(String(dbg.response.headers['content-type']), /application\/json/)
})

test('tapResponse handles all Node writeHead signatures, precedence over setHeader, and header redaction (#1845)', async (t) => {
  const store = await tmpStore('debug')
  const ids = {}
  const server = http.createServer((req, res) => {
    const ctx = store.start(req, { protocol: 'anthropic.messages', pathName: req.url })
    ids[req.url] = ctx.request_id
    store.tapResponse(ctx, res)
    res.once('finish', () => store.finish(ctx, { status: res.statusCode }))
    if (req.url === '/reason-obj') {
      res.setHeader('x-should-retry', 'true')
      res.setHeader('x-only-setheader', 'kept')
      res.writeHead(410, 'Gone', {
        'X-Should-Retry': 'false',
        'X-Request-ID': ctx.request_id,
        'Set-Cookie': 'panel=secret-cookie',
      })
      res.end('{"gone":true}')
      return
    }
    if (req.url === '/flat-array') {
      res.writeHead(409, [
        'X-Should-Retry',
        'false',
        'X-Request-ID',
        ctx.request_id,
        'Authorization',
        'Bearer sk-ant-oat01-ABCDEFGH12345678',
      ])
      res.end('{"conflict":true}')
      return
    }
    res.writeHead(409, 'Conflict', [
      ['X-Should-Retry', 'false'],
      ['X-Custom', 'tuple-val'],
    ])
    res.end('{"tuple":true}')
  })
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve))
  t.after(async () => {
    await new Promise((resolve) => server.close(resolve))
    store.db.close()
    fs.rmSync(store.dataDir, { recursive: true, force: true })
  })

  const base = `http://127.0.0.1:${server.address().port}`
  for (const route of ['/reason-obj', '/flat-array', '/tuple-array']) {
    const resp = await fetch(`${base}${route}`)
    await resp.text()
  }
  await new Promise((resolve) => setImmediate(resolve))

  const reasonObj = store.getDebug(ids['/reason-obj'])
  assert.equal(reasonObj.response.status, 410)
  assert.equal(reasonObj.response.headers['x-should-retry'], 'false')
  assert.equal(reasonObj.response.headers['x-only-setheader'], 'kept')
  assert.equal(reasonObj.response.headers['x-request-id'], ids['/reason-obj'])
  assert.equal(reasonObj.response.headers['set-cookie'], '***REDACTED***')

  const flatArr = store.getDebug(ids['/flat-array'])
  assert.equal(flatArr.response.status, 409)
  assert.equal(flatArr.response.headers['x-should-retry'], 'false')
  assert.equal(flatArr.response.headers['x-request-id'], ids['/flat-array'])
  assert.equal(flatArr.response.headers.authorization, '***REDACTED***')

  const tupleArr = store.getDebug(ids['/tuple-array'])
  assert.equal(tupleArr.response.status, 409)
  assert.equal(tupleArr.response.headers['x-should-retry'], 'false')
  assert.equal(tupleArr.response.headers['x-custom'], 'tuple-val')
})

test('normal mode persists sanitized #1705 / 410 error_details, upstream_type, and attempt correlation IDs (#1845)', async (t) => {
  const store = await tmpStore('normal')
  t.after(() => {
    try {
      store.db.close()
    } catch {}
    fs.rmSync(store.dataDir, { recursive: true, force: true })
  })

  const ctx409 = store.start(
    { method: 'POST', headers: {}, socket: {} },
    { protocol: 'anthropic.messages', pathName: '/v1/messages' },
  )
  const attempts = new RequestAttemptsRepo(store.db)
  attempts.begin({
    requestId: ctx409.request_id,
    attemptNo: 1,
    vmId: 'vm-11',
    accountId: 'acc-11',
    model: 'claude-sonnet-4-6',
    selectionReason: 'sticky',
  })
  attempts.complete(ctx409.request_id, 1, {
    upstreamStatus: 409,
    errorScope: 'request',
    errorCode: 'upstream_invalid_request',
    upstreamType: 'partial_provider_output_nonretryable',
    errorDetails: {
      upstream_type: 'partial_provider_output_nonretryable',
      retryable: false,
      prior_reason: 'client_cancelled',
      interrupted_at: 1795495209,
      retry_after_sec: 20,
      recovery_attempts: 1,
      max_recoveries: 2,
      recovery_exhausted: false,
      secret_prompt: 'must-drop',
      nested: { nope: true },
    },
    action: 'stop',
    terminalState: 'rejected',
    hopRequestId: '11111111-2222-4333-8444-555555555555',
    providerRunId: 'run_abc123',
    providerTurnId: 'turn_def456',
    providerAttemptId: 2,
    providerRequestId: 'req_upstream_789',
  })

  const sum409 = store.finish(ctx409, {
    status: 409,
    upstream_status: 409,
    model: 'claude-sonnet-4-6',
    vm_id: 'vm-11',
    account_id: 'acc-11',
    error_code: 'upstream_invalid_request',
    error_message: 'Provider output interrupted',
    upstream_type: 'partial_provider_output_nonretryable',
    error_details: {
      upstream_type: 'partial_provider_output_nonretryable',
      retryable: false,
      prior_reason: 'client_cancelled',
      interrupted_at: 1795495209,
      retry_after_sec: 20,
      recovery_attempts: 1,
      max_recoveries: 2,
      recovery_exhausted: false,
      internal_secret: 'sk-ant-oat01-ABCDEFGH12345678',
      raw_body: { prompt: 'secret' },
    },
  })

  const ctx410 = store.start(
    { method: 'POST', headers: {}, socket: {} },
    { protocol: 'anthropic.messages', pathName: '/v1/messages' },
  )
  store.finish(ctx410, {
    status: 410,
    upstream_status: 410,
    model: 'claude-sonnet-4-6',
    error_code: 'upstream_invalid_request',
    upstream_type: 'invalid_request_error',
    error_details: {
      retryable: false,
      reason: 'handoff_expired',
      unallowlisted: 'drop-me',
    },
  })

  assert.equal(sum409.upstream_type, 'partial_provider_output_nonretryable')
  assert.deepEqual(sum409.error_details, {
    upstream_type: 'partial_provider_output_nonretryable',
    retryable: false,
    prior_reason: 'client_cancelled',
    interrupted_at: 1795495209,
    retry_after_sec: 20,
    recovery_attempts: 1,
    max_recoveries: 2,
    recovery_exhausted: false,
  })
  // Normal mode writes no debug log, yet error_details & attempt IDs persist across reopen.
  assert.equal(store.listDebug({ limit: 5 }).length, 0)

  const reopened = await makeLogStore({ dataDir: store.dataDir, mode: 'normal' })
  t.after(() => reopened.db.close())
  const q = reopened.queryNormal({ q: 'partial_provider_output_nonretryable' })
  assert.equal(q.total, 1)
  assert.equal(q.items[0].upstream_type, 'partial_provider_output_nonretryable')
  assert.equal(q.items[0].error_details.prior_reason, 'client_cancelled')
  assert.equal(q.items[0].error_details.recovery_attempts, 1)
  assert.equal(q.items[0].error_details.internal_secret, undefined)

  const view = new UsageLogsView(reopened.db)
  const batch = view.listBatch({ q: 'partial_provider_output_nonretryable' })
  assert.equal(batch.logs.length, 1)
  const row = batch.logs[0]
  assert.equal(row.upstreamType, 'partial_provider_output_nonretryable')
  assert.deepEqual(row.errorDetails, sum409.error_details)
  assert.equal(row.providerChain.length, 1)
  assert.equal(row.providerChain[0].errorCode, 'upstream_invalid_request')
  assert.equal(row.providerChain[0].upstreamType, 'partial_provider_output_nonretryable')
  assert.equal(row.providerChain[0].errorDetails.prior_reason, 'client_cancelled')
  assert.equal(row.providerChain[0].errorDetails.secret_prompt, undefined)
  assert.equal(row.providerChain[0].hopRequestId, '11111111-2222-4333-8444-555555555555')
  assert.equal(row.providerChain[0].providerRunId, 'run_abc123')
  assert.equal(row.providerChain[0].providerTurnId, 'turn_def456')
  assert.equal(row.providerChain[0].providerAttemptId, 2)
  assert.equal(row.providerChain[0].providerRequestId, 'req_upstream_789')

  const row410 = view.listBatch({ request_id: ctx410.request_id }).logs[0]
  assert.equal(row410.upstreamType, 'invalid_request_error')
  assert.deepEqual(row410.errorDetails, {
    upstream_type: 'invalid_request_error',
    retryable: false,
    reason: 'handoff_expired',
  })

  const exported = view.exportRows({ limit: 10 })
  const csv = logsToCsv(exported.items)
  assert.match(csv, /upstream_type,error_details/)
  assert.match(csv, /partial_provider_output_nonretryable/)
  assert.match(csv, /handoff_expired/)
  assert.doesNotMatch(csv, /ABCDEFGH12345678/)
  const jsonl = logsToJsonl(exported.items)
  assert.match(jsonl, /"prior_reason":"client_cancelled"/)
  assert.doesNotMatch(jsonl, /ABCDEFGH12345678/)
})

test('PG7/P2/PG2: windowStatsAsync uses 2 array PERCENTILE_CONT calls with owner_user_id, keys ops-window by muted classes, and PG cleanup prunes request_attempts', async (t) => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-rlog-pg7-'))
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }))
  const { DashboardCache, MultiTierCacheClient } = await import('../../src/lib/cache/index.mjs')
  const cacheClient = new MultiTierCacheClient({ redisConfig: null })
  const cache = { client: cacheClient, dashboard: new DashboardCache(cacheClient) }
  t.after(() => cacheClient.close())

  const seenQueries = []
  const fakePool = {
    async query(sql, params = []) {
      seenQueries.push({ sql, params })
      if (/PERCENTILE_CONT/i.test(sql)) {
        return {
          rows: [
            {
              requests: '4',
              success: '4',
              errors: '0',
              status_429: '0',
              status_529: '0',
              status_503: '0',
              stream_requests: '4',
              ttft_samples: '4',
              input_tokens: '400',
              output_tokens: '100',
              cache_read_tokens: '0',
              cache_creation_tokens: '0',
              prompt_tokens: '400',
              total_cost: 0.2,
              dur_samples: '4',
              dur_avg: 150,
              dur_max: 300,
              dur_percentiles: [100, 220, 260, 295],
              ttft_count: '4',
              ttft_avg: 40,
              ttft_max: 80,
              ttft_percentiles: [30, 60, 70, 78],
            },
          ],
        }
      }
      if (/SUBSTR\(created_at, 1, 16\)/i.test(sql)) {
        return { rows: [{ minute: '2026-11-28T10:00', requests: '4', tokens: '500' }] }
      }
      if (/FROM request_attempts/i.test(sql)) {
        return { rows: [{ selection_reason: 'sticky', n: '3' }] }
      }
      return { rows: [] }
    },
  }

  const store = await makeLogStore({ dataDir: dir, mode: 'normal', cache, pgPool: fakePool })
  t.after(() => store.db.close())
  // Use the fake async pool only for the query-shape and cache assertions.
  let syncRepoCalled = false
  const origSyncWindow = store.repo.windowStats.bind(store.repo)
  store.repo.windowStats = (...args) => {
    syncRepoCalled = true
    return origSyncWindow(...args)
  }

  const since = '2026-11-28T09:00:00.000Z'
  const wTenant = await store.windowStatsAsync({ since, owner_user_id: 'u_tenant_1' })
  assert.equal(syncRepoCalled, false, 'tenant PG windowStatsAsync must use native async pgPool, not sync repo')
  assert.equal(wTenant.duration.p50_ms, 100)
  assert.equal(wTenant.duration.p95_ms, 260)
  assert.equal(wTenant.ttft.p99_ms, 78)

  const pctQuery = seenQueries.find((q) => /PERCENTILE_CONT/i.test(q.sql))
  assert.ok(pctQuery)
  const pctCalls = pctQuery.sql.match(/PERCENTILE_CONT\s*\(/gi) || []
  assert.equal(pctCalls.length, 2, 'must consolidate 8 scalar PERCENTILE_CONT calls into 2 array calls')
  assert.match(pctQuery.sql, /PERCENTILE_CONT\(ARRAY\[0\.5, 0\.9, 0\.95, 0\.99\]\)/i)
  assert.ok(pctQuery.params.includes('u_tenant_1'), 'owner_user_id must be pushed down to PG SQL')
  assert.doesNotMatch(pctQuery.sql, /\bIFNULL\s*\(/i)

  const attQuery = seenQueries.find((q) => /FROM request_attempts/i.test(q.sql))
  assert.ok(attQuery?.params.includes('u_tenant_1'), 'sticky attempts query must filter by owner_user_id')

  // P2: changing mutedErrorClasses must miss ops-window cache instead of returning stale cached entry
  const queriesBeforeMute = seenQueries.length
  await store.windowStatsAsync({ since, owner_user_id: 'u_tenant_1' })
  assert.equal(seenQueries.length, queriesBeforeMute, 'same mutedErrorClasses hits SWR cache')
  store.setConfig({ mutedErrorClasses: ['auth', 'rate_limit'] })
  await store.windowStatsAsync({ since, owner_user_id: 'u_tenant_1' })
  assert.ok(
    seenQueries.length > queriesBeforeMute,
    'changing mutedErrorClasses must produce a distinct ops-window cache key',
  )

  // PG2: periodic store.cleanup() also prunes expired request_attempts
  store._pgPool = storeDatabases.get(dir).pgPool
  const attempts = new RequestAttemptsRepo(store.db)
  attempts.record({
    requestId: 'req-old-att',
    attemptNo: 1,
    startedAt: new Date(Date.now() - 30 * 86400_000).toISOString(),
  })
  attempts.record({
    requestId: 'req-fresh-att',
    attemptNo: 1,
    startedAt: new Date().toISOString(),
  })
  const cleanRes = await store.cleanup()
  assert.equal(cleanRes.request_attempts, 1)
  assert.equal(attempts.list('req-old-att').length, 0)
  assert.equal(attempts.list('req-fresh-att').length, 1)

  // Cross-instance / post-flush continuation merge fallback: when parent row is already
  // persisted in DB (not in local PgLogWriter queue), mergeToolContinuationInQueue returns
  // false and RequestLogStore falls back to pgWriter.flush() + DB mergeToolContinuation.
  const parentRow = logOne(store, { model: 'gemini-2.5-pro', status: 200 })
  const baseDur = Number(store.repo.getByRequestId?.(parentRow.request_id)?.duration_ms ?? parentRow.duration_ms ?? 0)
  let flushCalls = 0
  const fakeWriter = {
    stats: () => ({ closed: false, activeChannels: 0 }),
    pending: () => 1,
    mergeToolContinuationInQueue: () => false,
    async flush() {
      flushCalls += 1
      return { queued: 0 }
    },
  }
  store._pgLogWriter = fakeWriter
  const contCtx = store.start(
    {
      method: 'POST',
      url: '/v1/messages',
      headers: {},
      socket: { remoteAddress: '127.0.0.1' },
    },
    { protocol: 'google.gemini', pathName: '/v1beta/models/gemini-2.5-pro:generateContent' },
  )
  contCtx.t0 = Date.now() - 75
  store.finish(contCtx, { merge_into_request_id: parentRow.request_id })
  await new Promise((r) => setTimeout(r, 20))
  assert.equal(flushCalls, 1, 'parent missing from local queue must trigger flush barrier before DB merge')
  const merged = store.db.prepare('SELECT duration_ms FROM usage_logs WHERE request_id = ?').get(parentRow.request_id)
  assert.ok(Number(merged.duration_ms) >= baseDur + 50, 'DB fallback merge must add continuation duration')
})

test('server shutdown drains requestLog.close() after flushWrites() and before closeCacheRuntime()', () => {
  const serverSrc = fs.readFileSync(new URL('../../src/server.mjs', import.meta.url), 'utf8')
  const flushIdx = serverSrc.indexOf('flushWrites()')
  const closeLogIdx = serverSrc.indexOf('requestLog?.close?.()')
  const closeCacheIdx = serverSrc.indexOf('closeCacheRuntime()', flushIdx)
  assert.ok(flushIdx > 0, 'server.mjs shutdown must call flushWrites()')
  assert.ok(closeLogIdx > flushIdx, 'server.mjs shutdown must drain requestLog.close() after flushWrites()')
  assert.ok(closeCacheIdx > closeLogIdx, 'server.mjs shutdown must drain requestLog.close() before closeCacheRuntime()')
})

test('bindResponseLogPersistence detaches bindLifecycle before close fallback so close-before-finish persists once without abort wipe (#2370)', async (t) => {
  const store = await tmpStore('normal')
  t.after(() => {
    store.close()
    fs.rmSync(store.dataDir, { recursive: true, force: true })
  })
  const liveEvents = []
  store._getCache = () => ({
    liveLogs: {
      startRequest: (id, meta) => liveEvents.push({ op: 'start', id, meta }),
      finishRequest: (id, summary) => liveEvents.push({ op: 'finish', id, summary }),
    },
  })
  let abortCalls = 0
  const origAbort = store.abort.bind(store)
  store.abort = (ctx) => {
    abortCalls++
    return origAbort(ctx)
  }

  // 1. Post-res.end() close-before-finish: handler exits normally while writableEnded=true,
  // writableFinished=false, then socket closes without emitting 'finish'.
  const req1 = Object.assign(new EventEmitter(), { method: 'POST', headers: {}, socket: {} })
  const res1 = Object.assign(new EventEmitter(), {
    statusCode: 200,
    writableEnded: false,
    writableFinished: false,
    destroyed: false,
    closed: false,
  })
  const ctx1 = store.start(req1, { protocol: 'openai.responses', pathName: '/v1/responses' })
  store.bindLifecycle(ctx1, req1, res1)
  let persistCalls1 = 0
  const persister1 = bindResponseLogPersistence(
    res1,
    () => {
      persistCalls1++
      store.finish(ctx1, {
        status: res1.statusCode,
        model: 'gpt-5.4',
        upstream_model: 'gpt-5.4',
        final_state: 'verified',
        usage: { input_tokens: 41, output_tokens: 13 },
      })
    },
    { requestLog: store, logCtx: ctx1 },
  )
  res1.writableEnded = true
  assert.equal(persister1.settleOnExit({ threw: false }), 'armed')
  res1.closed = true
  res1.destroyed = true
  res1.emit('close')
  assert.equal(persistCalls1, 1, 'close-before-finish must persist immediately without waiting for finish')
  // A subsequent 'finish' must remain a no-op (single-fire guarantee).
  res1.emit('finish')

  assert.equal(persistCalls1, 1)
  assert.equal(abortCalls, 0, 'bindLifecycle close-abort must be detached before close fallback runs')
  const finishes1 = liveEvents.filter((e) => e.op === 'finish' && e.id === ctx1.request_id)
  assert.equal(finishes1.length, 1, 'liveLogs must receive exactly one finish transition')
  assert.ok(finishes1[0].summary !== null, 'live:recent must never be transiently wiped with null summary')

  // 2. Handler threw: must abort live tracking and never persist partial logBag.
  const req2 = Object.assign(new EventEmitter(), { method: 'POST', headers: {}, socket: {} })
  const res2 = Object.assign(new EventEmitter(), {
    statusCode: 200,
    writableEnded: true,
    writableFinished: false,
    destroyed: false,
    closed: false,
  })
  const ctx2 = store.start(req2, { protocol: 'openai.responses', pathName: '/v1/responses' })
  store.bindLifecycle(ctx2, req2, res2)
  let persistCalls2 = 0
  const persister2 = bindResponseLogPersistence(
    res2,
    () => {
      persistCalls2++
      store.finish(ctx2, { status: 200, model: 'gpt-5.4' })
    },
    { requestLog: store, logCtx: ctx2 },
  )
  assert.equal(persister2.settleOnExit({ threw: true }), 'aborted')
  res2.emit('close')
  res2.emit('finish')
  assert.equal(persistCalls2, 0)
  assert.equal(abortCalls, 1)

  const rows = store.db
    .prepare('SELECT request_id, status, final_state, input_tokens, output_tokens FROM usage_logs ORDER BY created_at')
    .all()
  assert.deepEqual(
    rows.map((r) => ({ ...r })),
    [{ request_id: ctx1.request_id, status: 200, final_state: 'verified', input_tokens: 41, output_tokens: 13 }],
  )
})

test('RequestLogStore.finish invokes lifecycleTracker.recordRequest with committed-200 failure detection and gemini_environment_owners resolution', async () => {
  const store = await tmpStore('normal')
  const gemRaw = 'gemini-5566778899aabbccddeeff00'
  const gemSlot = `gemini:${gemRaw}`
  store.db
    .prepare('INSERT INTO gemini_environment_owners (env_id, owner_user_id, created_at) VALUES (?, ?, ?)')
    .run(gemRaw, 'tenant-gem', new Date().toISOString())

  const recorded = []
  store.setLifecycleTracker({
    recordRequest(entry) {
      recorded.push(entry)
    },
  })
  store.setSlotRegistry({ resolveSlotIdentity: () => ({ slot_code: 'g-01' }) })

  const ctxOk = store.start({ method: 'POST', headers: {} }, { protocol: 'google.gemini', pathName: '/v1beta/models' })
  const sumOk = store.finish(ctxOk, {
    status: 200,
    vm_id: gemSlot,
    account_id: gemRaw,
    final_state: 'verified',
    usage: { input_tokens: 100, output_tokens: 40 },
    total_cost: 0.12,
  })
  assert.equal(sumOk.vm_owner_user_id, 'tenant-gem')

  const ctxBroken200 = store.start(
    { method: 'POST', headers: {} },
    { protocol: 'google.gemini', pathName: '/v1beta/models' },
  )
  store.finish(ctxBroken200, {
    status: 200,
    vm_id: gemSlot,
    account_id: gemRaw,
    final_state: 'incomplete',
    usage: { input_tokens: 20, output_tokens: 5 },
  })

  assert.equal(recorded.length, 2)
  assert.equal(recorded[0].vm_id, gemSlot)
  assert.equal(recorded[0].ok, true)
  assert.equal(recorded[0].vm_owner_user_id, 'tenant-gem')
  assert.equal(recorded[1].ok, false, 'committed HTTP 200 with final_state=incomplete must record ok=false')
})
