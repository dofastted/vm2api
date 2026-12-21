// Offline test analysis only. No connections to the SUT or credentials required.
import fs from 'node:fs'
import assert from 'node:assert/strict'
import { reconcileApiKeyBilling } from './verify-closed-loop.mjs'

const groups = new Map()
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
    Math.max(...rows.map(r => r.backlog ?? 0)), stats(runs, 'drain'),
  ].join(','))
}
const fields = ['handoff', 'wire', 'pg', 'sched', 'decide', 'queue', 'receipt', 'wait', 'match', 'release', 'projection', 'offer_delay', 'offered_wire', 'upstream_eof']
console.log(['run', 'n', 'dispatch_rps', ...fields, 'wire_sse', 'wire_json', 'text_sse', 'end_sse', 'end_json', 'peak_events', 'drain'].join(','))
for (const path of process.argv.slice(2)) {
  const text = fs.readFileSync(path, 'utf8')
  assert.match(text, /test result: ok\. 1 passed/)
  const line = text.split('\n').find(l => l.startsWith('DISPATCH '))
  const run = JSON.parse(line.slice('DISPATCH '.length))
  const check = reconcileApiKeyBilling([run.billing.key], [run.billing.usage])
  assert.ok(check.passed && check.totalKeysChecked === 1, JSON.stringify(check.diffs))
  report(path, [run])
  const group = run.mode
  if (!groups.has(group)) groups.set(group, [])
  groups.get(group).push(run)
}
for (const [group, runs] of groups) report(group, runs)
