#!/usr/bin/env node
/**
 * Compare baseline vs candidate summary.json files produced by run.mjs.
 *
 * Usage:
 *   node scripts/perf/pg-redis-inheritance/compare.mjs <baseline-summary.json> <candidate-summary.json>
 */

import { readFileSync } from 'node:fs'

const [basePath, candPath] = process.argv.slice(2)
if (!basePath || !candPath) {
  console.error('Usage: compare.mjs <baseline-summary.json> <candidate-summary.json>')
  process.exit(2)
}

const base = JSON.parse(readFileSync(basePath, 'utf8'))
const cand = JSON.parse(readFileSync(candPath, 'utf8'))

const keyOf = (r) => `${r.name}|${r.mode}|${r.concurrency}`
const candMap = new Map(cand.results.map((r) => [keyOf(r), r]))

function pctDelta(before, after) {
  if (!before) return 'n/a'
  const pct = ((after - before) / before) * 100
  const sign = pct > 0 ? '+' : ''
  return `${sign}${pct.toFixed(1)}%`
}

console.log(`Baseline:  ${base.commit} (${base.label})`)
console.log(`Candidate: ${cand.commit} (${cand.label})\n`)
console.log(
  '| Endpoint / Mode | c | n | p50 base -> cand (Δ) | p95 base -> cand (Δ) | SQL/req base -> cand (Δ) | err (b/c) |',
)
console.log('|---|---:|---:|---:|---:|---:|---:|')

for (const b of base.results) {
  const c = candMap.get(keyOf(b))
  if (!c) continue
  console.log(
    `| \`${b.name}\` (${b.mode}) | ${b.concurrency} | ${b.samples}/${c.samples} | ${b.p50_ms} -> ${c.p50_ms} ms (${pctDelta(b.p50_ms, c.p50_ms)}) | ${b.p95_ms} -> ${c.p95_ms} ms (${pctDelta(b.p95_ms, c.p95_ms)}) | ${b.sql_calls_per_req} -> ${c.sql_calls_per_req} (${pctDelta(b.sql_calls_per_req, c.sql_calls_per_req)}) | ${b.errors}/${c.errors} |`,
  )
}
