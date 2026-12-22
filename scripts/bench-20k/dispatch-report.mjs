// Offline test analysis only. No connections to the SUT or credentials required.
import fs from 'node:fs'
import assert from 'node:assert/strict'
import { reconcileApiKeyBilling } from './verify-closed-loop.mjs'

const groups = new Map()
const coordination = ['grant', 'busy', 'sleep', 'residual', 'rounding']
const counters = ['misses', 'wakes', 'suppressed']
const streamParts = ['handoff', 'pg', 'queue', 'work', 'other']
// Ordered, disjoint spans. The first part starts in gateway middleware. The
// final one ends when Rust hands the attempt to the upstream transport.
const pathParts = [
  'to_unified',
  'parse',
  'gates',
  'policy',
  'redis_hint',
  'pg_pool',
  'pg_setup',
  'pg_lock',
  'pg_insert',
  'pg_commit',
  'before_match',
  'sched',
  'slot_context',
  'build',
]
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
const ingressFields = ['pre_pg', ...ingressParts]
const earlyFields = [...ingressFields, 'parse', 'gates', 'policy', 'redis_hint']
const gateParts = ['gate_setup', 'gate_policy', 'gate_identity', 'gate_refusal', 'gate_hard', 'gate_review']
function gateDetails(rows) {
  if (rows.some((r) => r.gate_setup == null)) return Array(gateParts.length * 2).fill('')
  for (const r of rows) {
    const total = gateParts.reduce((sum, field) => sum + r[field], 0)
    assert.ok(total <= r.gates && r.gates - total < gateParts.length, 'invalid gate timeline')
  }
  const sse = rows.filter((r) => r.stream)
  const early = [...sse].sort((a, b) => b.pre_pg - a.pre_pg).slice(0, Math.ceil(sse.length * 0.05))
  return [...gateParts.map((key) => stats(sse, key)), ...gateParts.map((key) => mean(early, key, 1000))]
}
function ingress(rows) {
  if (rows[0].pre_pg == null) return Array(ingressFields.length * 2 + earlyFields.length).fill('')
  for (const r of rows) {
    const inner = ingressParts.reduce((sum, field) => sum + r[field], 0)
    const outer = r.to_unified + r.parse + r.gates + r.policy + r.redis_hint
    assert.ok(inner <= r.to_unified && r.to_unified - inner < ingressParts.length, 'invalid HTTP timeline')
    assert.ok(outer <= r.pre_pg && r.pre_pg - outer < 5, 'invalid timeline before PG')
  }
  const sse = rows.filter((r) => r.stream)
  const slow = [...sse].sort((a, b) => b.handoff - a.handoff).slice(0, Math.ceil(sse.length * 0.05))
  const early = [...sse].sort((a, b) => b.pre_pg - a.pre_pg).slice(0, Math.ceil(sse.length * 0.05))
  return [
    ...ingressFields.map((key) => stats(sse, key)),
    ...ingressFields.map((key) => mean(slow, key, 1000)),
    ...earlyFields.map((key) => mean(early, key, 1000)),
  ]
}
const identitySteps = ['identity_cache', 'identity_store', 'identity_finish']
const refusalSteps = ['refusal_native', 'refusal_snapshot', 'refusal_chunks', 'refusal_replay']
const gateSteps = [...identitySteps, ...refusalSteps]
const cpuFields = ['identity', 'refusal']
const gateColumns = [
  'sse_ban_misses',
  'sse_snapshot_scans',
  'sse_ban_reloads',
  'sse_cold_store',
  'sse_warm_store',
  'sse_config',
  'sse_native_after_config',
  ...gateSteps.map((k) => 'sse_' + k),
  ...cpuFields.flatMap((k) =>
    ['wall', 'cpu', 'samples', ...(k === 'identity' ? identitySteps : refusalSteps)].map(
      (p) => 'tail_' + (p.startsWith(k + '_') ? p : k + '_' + p),
    ),
  ),
]

function riskDetails(rows) {
  if (rows.some((r) => r.identity_cache == null)) return Array(gateColumns.length).fill('')
  for (const r of rows) {
    for (const [parent, keys] of [
      ['gate_identity', identitySteps],
      ['gate_refusal', refusalSteps],
    ]) {
      const sum = keys.reduce((n, k) => n + r[k], 0)
      assert.ok(sum <= r[parent] && r[parent] - sum < keys.length, parent)
    }
  }
  const stream = rows.filter((r) => r.stream)
  const config = stream.filter((r) => Number.isFinite(r.config_us))
  for (const r of config) assert.ok(r.config_us <= r.refusal_native)
  return [
    stream.filter((r) => r.ban_miss).length,
    stream.filter((r) => r.snapshot_scan).length,
    stream.every((r) => r.ban_reload != null) ? stream.filter((r) => r.ban_reload).length : '',
    stats(stream.filter((r) => r.ban_reload), 'identity_store'),
    stats(stream.filter((r) => r.ban_miss && r.ban_reload === false), 'identity_store'),
    stats(config, 'config_us'),
    stats(config.map((r) => ({ rest: r.refusal_native - r.config_us })), 'rest'),
    ...gateSteps.map((k) => stats(stream, k)),
    ...cpuFields.flatMap((k) => {
      const key = 'gate_' + k
      const slow = [...stream].sort((a, b) => b[key] - a[key]).slice(0, Math.ceil(stream.length * 0.05))
      const cpu = slow.filter((r) => Number.isFinite(r[k + '_cpu']))
      const steps = k === 'identity' ? identitySteps : refusalSteps
      return [
        mean(slow, key, 1000),
        cpu.length ? mean(cpu, k + '_cpu', 1000) : '',
        cpu.length,
        ...steps.map((s) => mean(slow, s, 1000)),
      ]
    }),
  ]
}
function alignment(rows) {
  if (rows[0].slot_context == null) return Array(pathParts.length * 2).fill('')
  for (const r of rows) {
    assert.equal(r.matched, `api_endpoint:ep${r.slot}`)
    const sum = pathParts.reduce((n, k) => n + r[k], 0)
    assert.ok(sum <= r.handoff && r.handoff - sum < pathParts.length, 'invalid dispatch timeline')
  }
  const sse = rows.filter((r) => r.stream).sort((a, b) => b.handoff - a.handoff)
  const tail = sse.slice(0, Math.ceil(sse.length * 0.05))
  return [...pathParts.map((key) => stats(sse, key)), ...pathParts.map((key) => mean(tail, key, 1000))]
}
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
// Keep a common cohort for phase attribution. Gateway assignment follows
// two_gateways' fixed routing of measured ids 30..113.
const limitedTail = ['handoff', 'before_pg', 'pg', 'before_match', 'queue', 'work', 'after_sched']
function limitedDiagnostics(rows, run) {
  if (!run.pids || rows[0]?.slot_context == null) return Array(limitedTail.length + 2).fill('')
  const width = run.balanced ? 2 : 4
  const gatewayB = (r) => (Number(r.id.slice(6)) - 30) % width === width - 1
  const slow = [...rows]
    .sort((a, b) => b.handoff - a.handoff)
    .slice(0, Math.ceil(rows.length * 0.05))
    .map((r) => ({
      ...r,
      before_pg: r.to_unified + r.parse + r.gates + r.policy + r.redis_hint,
      work: r.sched - r.queue,
      after_sched: r.slot_context + r.build,
    }))
  return [
    stats(
      rows.filter((r) => !gatewayB(r)),
      'handoff',
    ),
    stats(rows.filter(gatewayB), 'handoff'),
    ...limitedTail.map((k) => mean(slow, k, 1000)),
  ]
}
const waitTimes = ['sleep', 'first_wait', 'repeat_wait', 'multi_wait', 'notice_age']
const waitCounters = ['wakes', 'requeues', 'misses', 'after_wake_busy', 'deferred', 'unrelated', 'redirects', 'other_grant', 'refresh']
const waitColumns = [
  'board_live', 'sse_queued_count', 'sse_repeat_count', 'sse_notice_count',
  ...waitTimes.map((k) => 'sse_' + k),
  ...waitCounters.map((k) => 'sse_mean_' + k),
  ...['handoff', 'first_wait', 'repeat_wait', 'multi_wait', 'grant', 'busy', 'pre_pg', 'pg', 'net_sched', ...waitCounters].map((k) => 'queue_tail_' + k),
  'dispatch_tail_first_wait', 'dispatch_tail_repeat_wait', 'dispatch_tail_multi_wait',
  'sse_flexible_wait', 'sse_restricted_wait',
]
function queueBreakdown(rows, runs) {
  if (rows[0].first_wait == null) return Array(waitColumns.length).fill('')
  const mode = (r) => r.match_mode ?? (r.live ? 'live' : 'off')
  const variant = mode(runs[0])
  assert.ok(runs.every((r) => mode(r) === variant && r.live === (variant !== 'off')), 'mixed board modes')
  for (const r of rows) {
    assert.equal(r.first_wait + r.repeat_wait, r.sleep)
    assert.ok(r.multi_wait <= r.sleep && r.after_wake_busy <= r.misses)
    if (r.wakes < 2) assert.equal(r.repeat_wait, 0)
    if (!runs[0].live) assert.equal(r.redirects, 0)
    if (Number(r.id.slice(6)) % 3 === 0) {
      assert.equal(r.multi_wait, 0)
      if (variant === 'flex') assert.equal(r.redirects, 0, 'sole candidate was skipped')
    }
  }
  const stream = rows.filter((r) => r.stream).map((r) => ({
    ...r, other_grant: Number(r.other_grant), requeues: Math.max(0, r.wakes - 1), net_sched: r.sched - r.sleep,
  }))
  const worst = (k) => [...stream].sort((a, b) => b[k] - a[k]).slice(0, Math.ceil(stream.length * 0.05))
  const queue = worst('sleep')
  const dispatch = worst('handoff')
  const limited = (r) => Number(r.id.slice(6)) % 3 === 0
  return [
    Number(runs[0].live), stream.filter((r) => r.wakes > 0).length, stream.filter((r) => r.wakes > 1).length,
    stream.filter((r) => Number.isFinite(r.notice_age)).length,
    ...waitTimes.map((k) => stats(stream, k)),
    ...waitCounters.map((k) => mean(stream, k)),
    ...['handoff', 'first_wait', 'repeat_wait', 'multi_wait', 'grant', 'busy', 'pre_pg', 'pg', 'net_sched'].map((k) => mean(queue, k, 1000)),
    ...waitCounters.map((k) => mean(queue, k)),
    ...['first_wait', 'repeat_wait', 'multi_wait'].map((k) => mean(dispatch, k, 1000)),
    stats(stream.filter((r) => !limited(r)), 'sleep'), stats(stream.filter(limited), 'sleep'),
  ]
}
function report(label, runs) {
  const rows = runs.flatMap((r) => r.rows)
  const span = runs.reduce((sum, run) => {
    const first = Math.min(...run.rows.map((r) => r.ingress))
    return sum + Math.max(...run.rows.map((r) => r.ingress + r.wire)) - first
  }, 0)
  const stream = rows.filter((r) => r.stream)
  const other = rows.filter((r) => !r.stream)
  const limited = stream.filter((r) => Number(r.id.slice(6)) % 3 === 0)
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
      ...diagnostics(rows, runs),
      ...(runs[0].pids ? streamTail(rows) : Array(streamParts.length + 2).fill('')),
      ...alignment(rows),
      ...(runs[0].pids
        ? [
            stats(limited, 'queue'),
            stats(limited, 'pg'),
            stats(limited, 'sched'),
            stats(limited, 'wire'),
            stats(limited, 'token'),
            stats(limited, 'end'),
          ]
        : Array(6).fill('')),
      ...limitedDiagnostics(limited, runs[0]),
      ...ingress(rows),
      ...gateDetails(rows),
      ...riskDetails(rows),
      ...queueBreakdown(rows, runs),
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
    ...diagnosticFields,
    ...streamParts.map((k) => 'slow5_sse_mean_' + k),
    'handoff_sse_restricted',
    'handoff_sse_flexible',
    ...pathParts.map((k) => 'sse_' + k),
    ...pathParts.map((k) => 'tail_sse_' + k),
    'limited_queue',
    'limited_pg',
    'limited_sched',
    'limited_wire',
    'limited_token',
    'limited_end',
    'limited_gateway_a',
    'limited_gateway_b',
    ...limitedTail.map((k) => 'slow5_limited_mean_' + k),
    ...ingressFields.map((k) => 'sse_' + k),
    ...ingressFields.map((k) => 'tail_sse_' + k),
    ...earlyFields.map((k) => 'pre_pg_tail_' + k),
    ...gateParts.map((k) => 'sse_' + k),
    ...gateParts.map((k) => 'pre_pg_tail_' + k),
    ...gateColumns,
    ...waitColumns,
  ].join(','),
)
for (const path of process.argv.slice(2)) {
  const text = fs.readFileSync(path, 'utf8')
  assert.match(text, /test result: ok\. 1 passed/)
  const line = text.split('\n').find((l) => l.startsWith('DISPATCH '))
  const run = JSON.parse(line.slice('DISPATCH '.length))
  if (run.pids) {
    const arm = path.match(/-(previous|rpm|guard)\.out$/)?.[1]
    if (arm) {
      assert.equal(run.mode, 'shared')
      run.mode = arm
    }
    assert.equal(new Set(run.pids).size, 2)
    if (run.rows[0].ingress_id != null) {
      for (const name of ['ingress_id', 'lease_id']) {
        assert.ok(run.rows.every((r) => typeof r[name] === 'string' && r[name].length > 0))
        assert.equal(new Set(run.rows.map((r) => r[name])).size, run.rows.length, name)
      }
    }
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
