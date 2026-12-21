// Offline test analysis only. No connections to the SUT or credentials required.
import fs from 'node:fs'
import assert from 'node:assert/strict'
import { reconcileApiKeyBilling } from './verify-closed-loop.mjs'

const groups = new Map()
const pathParts = [
  'to_unified', 'parse', 'gates', 'policy', 'redis_hint', 'pg_pool', 'pg_setup',
  'pg_lock', 'pg_insert', 'pg_commit', 'before_match', 'sched', 'slot_context', 'build',
]
function checkAlignment(rows) {
  for (const field of ['ingress_id', 'lease_id']) {
    assert.ok(rows.every(r => typeof r[field] === 'string' && r[field].length > 0))
    assert.equal(new Set(rows.map(r => r[field])).size, rows.length)
  }
  for (const r of rows) {
    assert.equal(r.matched, `api_endpoint:ep${r.slot}`)
    const sum = pathParts.reduce((n, k) => n + r[k], 0)
    assert.ok(sum <= r.handoff && r.handoff - sum < pathParts.length, 'invalid dispatch timeline')
  }
}
function stats(rows, field) {
  const values = rows.map(r => r[field]).filter(Number.isFinite).sort((a, b) => a - b)
  if (!values.length) return ''
  return [0.5, 0.95, 0.99].map(p => (values[Math.ceil(p * values.length) - 1] / 1000).toFixed(3)).join('/')
}
function report(label, runs) {
  const rows = runs.flatMap(r => r.rows)
  const span = runs.reduce((sum, run) => {
    const first = Math.min(...run.rows.map(r => r.ingress))
    return sum + Math.max(...run.rows.map(r => r.ingress + r.wire)) - first
  }, 0)
  const stream = rows.filter(r => r.stream)
  const other = rows.filter(r => !r.stream)
  console.log([label, rows.length, (1e6 * rows.length / span).toFixed(1),
    ...fields.map(f => stats(rows, f)),
    stats(stream, 'wire'), stats(other, 'wire'), stats(stream, 'token'), stats(stream, 'end'), stats(other, 'end'),
    runs[0].pids ? '' : Math.max(...rows.map(r => r.backlog ?? 0)), stats(runs, 'drain'),
    stats(stream, 'handoff'), stats(other, 'handoff'),
    stats(rows.map(r => ({ work: r.sched - r.queue })), 'work'),
    ...['holds', 0, 1, 2].map(key => runs[0].pids
      ? Math.max(...runs.map(r => key === 'holds' ? r.holds : r.missing[key])) : ''),
    ...pathParts.map(k => stats(stream, k)),
  ].join(','))
}
const fields = ['handoff', 'wire', 'pg', 'sched', 'decide', 'queue', 'receipt', 'wait', 'match', 'release', 'projection', 'offer_delay', 'offered_wire', 'upstream_eof']
console.log(['run', 'n', 'dispatch_rps', ...fields, 'wire_sse', 'wire_json', 'text_sse', 'end_sse', 'end_json', 'peak_events', 'drain',
  'handoff_sse', 'handoff_json', 'sched_minus_queue', 'tail_holds', 'tail_bills_missing', 'tail_usage_missing', 'tail_attempts_missing',
  ...pathParts.map(k => 'sse_' + k)].join(','))
for (const path of process.argv.slice(2)) {
  const text = fs.readFileSync(path, 'utf8')
  assert.match(text, /test result: ok\. 1 passed/)
  const line = text.split('\n').find(l => l.startsWith('DISPATCH '))
  const run = JSON.parse(line.slice('DISPATCH '.length))
  if (run.pids) {
    if (run.rows.some(r => r.ingress_id != null)) checkAlignment(run.rows)
    assert.equal(new Set(run.pids).size, 2)
    assert.equal(new Set(run.rows.map(r => r.id)).size, 84)
    assert.equal(run.rows.length, 84)
    assert.equal(run.rows.filter(r => r.stream).length, 67)
    assert.equal(Number(run.billing.key.requests), 114)
  }
  const check = reconcileApiKeyBilling([run.billing.key], [run.billing.usage])
  assert.ok(check.passed && check.totalKeysChecked === 1, JSON.stringify(check.diffs))
  report(path, [run])
  const group = run.pids ? [run.balanced ? '1x1' : '3x1', run.interval_ms, run.mode].join('-') : run.mode
  if (!groups.has(group)) groups.set(group, [])
  groups.get(group).push(run)
}
for (const [group, runs] of groups) report(group, runs)
