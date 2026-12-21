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
const coordination = ['grant', 'busy', 'sleep', 'residual', 'rounding']
const counters = ['misses', 'wakes', 'suppressed']
const streamParts = ['handoff', 'pg', 'queue', 'work', 'other']
function streamTail(rows) {
  // dual::send routes every third benchmark ID to the second node only.
  const restricted = (r) => Number(r.id.slice('bench-'.length)) % 3 === 0
  const streams = rows.filter((r) => r.stream).sort((a, b) => b.handoff - a.handoff)
  assert.ok(streams.every((r) => /^bench-\d+$/.test(r.id) && (!restricted(r) || r.slot === 2)))
  const slow = streams.slice(0, Math.ceil(streams.length * 0.05)).map((r) => ({
    ...r,
    work: r.sched - r.queue,
    other: r.handoff - r.pg - r.sched,
  }))
  return [
    ...streamParts.map((k) => mean(slow, k, 1000)),
    stats(streams.filter(restricted), 'handoff'),
    stats(
      streams.filter((r) => !restricted(r)),
      'handoff',
    ),
  ]
}
const mean = (rows, key, unit = 1) => (rows.reduce((sum, r) => sum + r[key], 0) / rows.length / unit).toFixed(3)
function diagnostics(rows, runs) {
  if (!runs[0].releases?.length) return Array(diagnosticFields.length).fill('')
  const batches = runs.flatMap((run) => run.releases.map(([size, lag, write]) => ({ size, lag, write })))
  const samples = rows.map((r) => {
    assert.equal(r.wins, 1)
    const residual = r.sched - r.sleep - r.grant - r.busy
    assert.ok(residual >= -2, 'overlapping coordination durations')
    return { ...r, suppressed: r.suppressed ?? 0, residual, rounding: r.sleep - r.queue }
  })
  // Same requests for every component. Independent percentiles are not additive.
  samples.sort((a, b) => b.sched - b.queue - (a.sched - a.queue))
  const tail = samples.slice(0, Math.ceil(samples.length * 0.05))
  const atP95 = samples[samples.length - Math.ceil(samples.length * 0.95)]
  return [
    ...coordination.map((k) => stats(samples, k)),
    ...counters.map((k) => mean(samples, k)),
    mean(batches, 'size'),
    stats(batches, 'lag'),
    stats(batches, 'write'),
    ...coordination.map((k) => mean(tail, k, 1000)),
    ...counters.map((k) => mean(tail, k)),
    ...coordination.map((k) => (atP95[k] / 1000).toFixed(3)),
    ...counters.map((k) => atP95[k]),
  ]
}
const diagnosticFields = [
  ...coordination,
  ...counters.map((k) => k + '_avg'),
  'batch_avg',
  'oldest_release_wait',
  'release_rtt',
  ...[...coordination, ...counters].map((k) => 'slow5_mean_' + k),
  ...[...coordination, ...counters].map((k) => 'at_p95_' + k),
]
function stats(rows, field) {
  const values = rows
    .map((r) => r[field])
    .filter(Number.isFinite)
    .sort((a, b) => a - b)
  if (!values.length) return ''
  return [0.5, 0.95, 0.99].map((p) => (values[Math.ceil(p * values.length) - 1] / 1000).toFixed(3)).join('/')
}
const ingressParts = [
  'credential_lookup',
  'credential_checks',
  'router_other',
  'pre_read',
  'read_body',
  'decode',
  'platform',
  'auth',
  'key_checks',
  'rpm',
  'deadline',
  'concurrency',
  'bridge',
  'context',
]
const beforePg = ['to_unified', 'parse', 'gates', 'policy', 'redis_hint']
const pgParts = ['pg_pool', 'pg_setup', 'pg_lock', 'pg_insert', 'pg_commit']
const gateParts = ['gate_setup', 'gate_policy', 'gate_identity', 'gate_refusal', 'gate_hard', 'gate_review']
const stages = ['pre_pg', ...ingressParts, ...beforePg, ...gateParts, ...pgParts, 'before_match']
const sseStages = stages.filter((k) => !pathParts.includes(k))
const timingColumns = [
  ...sseStages.map((k) => 'sse_' + k),
  ...stages.map((k) => 'pre_pg_tail_' + k),
  ...stages.map((k) => 'handoff_tail_' + k),
]

function checkSpan(row, field, parts) {
  const total = parts.reduce((n, k) => n + row[k], 0)
  assert.ok(total <= row[field] && row[field] - total < parts.length, 'invalid timeline for ' + field)
}

function ingress(rows) {
  // Older and single-gateway samples do not have these markers.
  if (rows.every((r) => r.pre_pg == null)) return Array(timingColumns.length).fill('')
  for (const row of rows) {
    checkSpan(row, 'to_unified', ingressParts)
    checkSpan(row, 'pre_pg', beforePg)
    checkSpan(row, 'pg', pgParts)
    if (row.gate_setup != null) checkSpan(row, 'gates', gateParts)
    assert.ok(row.pre_pg + row.pg + row.before_match + row.sched <= row.handoff)
  }
  const sse = rows.filter((r) => r.stream)
  const tail = (field) => {
    const slow = [...sse].sort((a, b) => b[field] - a[field]).slice(0, Math.ceil(sse.length * 0.05))
    return stages.map((k) =>
      slow.length && slow.every((r) => Number.isFinite(r[k]))
        ? (slow.reduce((n, r) => n + r[k], 0) / slow.length / 1000).toFixed(3)
        : '',
    )
  }
  return [...sseStages.map((k) => stats(sse, k)), ...tail('pre_pg'), ...tail('handoff')]
}

function report(label, runs) {
  const rows = runs.flatMap((r) => r.rows)
  const span = runs.reduce((sum, run) => {
    const first = Math.min(...run.rows.map((r) => r.ingress))
    return sum + Math.max(...run.rows.map((r) => r.ingress + r.wire)) - first
  }, 0)
  const stream = rows.filter((r) => r.stream)
  const other = rows.filter((r) => !r.stream)
  console.log(
    [
      label,
      rows.length,
      ((1e6 * rows.length) / span).toFixed(1),
      ...fields.map((f) => stats(rows, f)),
      stats(stream, 'wire'),
      stats(other, 'wire'),
      stats(stream, 'token'),
      stats(stream, 'end'),
      stats(other, 'end'),
      runs[0].pids ? '' : Math.max(...rows.map((r) => r.backlog ?? 0)),
      stats(runs, 'drain'),
      stats(stream, 'handoff'),
      stats(other, 'handoff'),
      stats(
        rows.map((r) => ({ work: r.sched - r.queue })),
        'work',
      ),
      ...['holds', 0, 1, 2].map((key) =>
        runs[0].pids ? Math.max(...runs.map((r) => (key === 'holds' ? r.holds : r.missing[key]))) : '',
      ),
      ...pathParts.map((k) => stats(stream, k)),
      ...ingress(rows),
      ...diagnostics(rows, runs),
      ...(runs[0].pids ? streamTail(rows) : Array(streamParts.length + 2).fill('')),
    ].join(','),
  )
}
const fields = [
  'handoff',
  'wire',
  'pg',
  'sched',
  'decide',
  'queue',
  'receipt',
  'wait',
  'match',
  'release',
  'projection',
  'offer_delay',
  'offered_wire',
  'upstream_eof',
]
console.log(
  [
    'run',
    'n',
    'dispatch_rps',
    ...fields,
    'wire_sse',
    'wire_json',
    'text_sse',
    'end_sse',
    'end_json',
    'peak_events',
    'drain',
    'handoff_sse',
    'handoff_json',
    'sched_minus_queue',
    'tail_holds',
    'tail_bills_missing',
    'tail_usage_missing',
    'tail_attempts_missing',
    ...pathParts.map((k) => 'sse_' + k),
    ...timingColumns,
    ...diagnosticFields,
    ...streamParts.map((k) => 'slow5_sse_mean_' + k),
    'handoff_sse_restricted',
    'handoff_sse_flexible',
  ].join(','),
)
for (const path of process.argv.slice(2)) {
  const text = fs.readFileSync(path, 'utf8')
  assert.match(text, /test result: ok\. 1 passed/)
  const line = text.split('\n').find((l) => l.startsWith('DISPATCH '))
  const run = JSON.parse(line.slice('DISPATCH '.length))
  if (run.pids) {
    if (run.rows.some(r => r.ingress_id != null)) checkAlignment(run.rows)
    if (path.endsWith('-previous.out')) {
      assert.equal(run.mode, 'shared')
      run.mode = 'previous'
    }
    assert.equal(new Set(run.pids).size, 2)
    assert.equal(new Set(run.rows.map((r) => r.id)).size, 84)
    assert.equal(run.rows.length, 84)
    assert.equal(run.rows.filter((r) => r.stream).length, 67)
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
