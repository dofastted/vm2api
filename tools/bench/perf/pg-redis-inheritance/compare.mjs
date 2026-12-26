#!/usr/bin/env node
/**
 * Compare baseline vs candidate summary.json files produced by run.mjs.
 *
 * Strictly validates case-set equality, sample-count alignment, error counts/rates,
 * and SQL isolation status. Exits non-zero with detailed diffs on any mismatch or
 * error regression.
 *
 * Usage:
 *   node tools/bench/perf/pg-redis-inheritance/compare.mjs [--allow-error-improvement] \
 *     <baseline-summary.json> <candidate-summary.json>
 */

import { readFileSync } from 'node:fs'

function parseArgs(argv) {
  let allowErrorImprovement = false
  const positional = []
  for (let i = 2; i < argv.length; i += 1) {
    const a = argv[i]
    if (a === '--allow-error-improvement') {
      allowErrorImprovement = true
    } else if (a.startsWith('-')) {
      console.error(`Unknown option: ${a}`)
      console.error('Usage: compare.mjs [--allow-error-improvement] <baseline-summary.json> <candidate-summary.json>')
      process.exit(2)
    } else {
      positional.push(a)
    }
  }
  if (positional.length !== 2) {
    console.error('Usage: compare.mjs [--allow-error-improvement] <baseline-summary.json> <candidate-summary.json>')
    process.exit(2)
  }
  return { allowErrorImprovement, basePath: positional[0], candPath: positional[1] }
}

const keyOf = (r) => `${r.name}|${r.mode}|${r.concurrency}`

function indexResults(summary, sideName, failures) {
  const map = new Map()
  const order = []
  if (!Array.isArray(summary?.results) || summary.results.length === 0) {
    failures.push(`${sideName} summary has no results array`)
    return { map, order }
  }
  for (const r of summary.results) {
    const k = keyOf(r)
    if (map.has(k)) {
      failures.push(`Duplicate case key in ${sideName}: ${k}`)
      continue
    }
    map.set(k, r)
    order.push(k)
  }
  return { map, order }
}

function pctDelta(before, after) {
  if (!before) return 'n/a'
  const pct = ((after - before) / before) * 100
  const sign = pct > 0 ? '+' : ''
  return `${sign}${pct.toFixed(1)}%`
}

function fmtRate(errors, samples) {
  if (!samples) return 'n/a'
  return `${((errors / samples) * 100).toFixed(2)}%`
}

const { allowErrorImprovement, basePath, candPath } = parseArgs(process.argv)
const base = JSON.parse(readFileSync(basePath, 'utf8'))
const cand = JSON.parse(readFileSync(candPath, 'utf8'))

const failures = []
const notes = []

if (cand.passed === false) {
  const details = [...(cand.threshold_violations || []), ...(cand.isolation_violations || [])]
  failures.push(`Candidate run reported passed=false${details.length ? `: ${details.join('; ')}` : ''}`)
}
if (Array.isArray(base.isolation_violations) && base.isolation_violations.length > 0) {
  failures.push(`Baseline run reported SQL isolation violations: ${base.isolation_violations.join('; ')}`)
}
if (Array.isArray(cand.isolation_violations) && cand.isolation_violations.length > 0) {
  failures.push(`Candidate run reported SQL isolation violations: ${cand.isolation_violations.join('; ')}`)
}

const baseIdx = indexResults(base, 'baseline', failures)
const candIdx = indexResults(cand, 'candidate', failures)

const allKeys = [...baseIdx.order]
for (const k of candIdx.order) {
  if (!baseIdx.map.has(k)) {
    allKeys.push(k)
  }
}

console.log(`Baseline:  ${base.commit} (${base.label})`)
console.log(`Candidate: ${cand.commit} (${cand.label})`)
if (base.sql_isolation || cand.sql_isolation) {
  const bRole = base.sql_isolation?.app_user || 'unfiltered'
  const cRole = cand.sql_isolation?.app_user || 'unfiltered'
  console.log(`SQL role:  baseline=${bRole}, candidate=${cRole}`)
}
console.log('')
console.log(
  '| Endpoint / Mode | c | n | p50 base -> cand (Δ) | p95 base -> cand (Δ) | SQL/req base -> cand (Δ) | err (b/c) |',
)
console.log('|---|---:|---:|---:|---:|---:|---:|')

for (const k of allKeys) {
  const b = baseIdx.map.get(k)
  const c = candIdx.map.get(k)
  if (!b && c) {
    failures.push(`Extra case in candidate (missing in baseline): ${k}`)
    console.log(
      `| \`${c.name}\` (${c.mode}) | ${c.concurrency} | MISSING/${c.samples} | MISSING -> ${c.p50_ms} ms | MISSING -> ${c.p95_ms} ms | MISSING -> ${c.sql_calls_per_req} | MISSING/${c.errors} |`,
    )
    continue
  }
  if (b && !c) {
    failures.push(`Missing case in candidate: ${k}`)
    console.log(
      `| \`${b.name}\` (${b.mode}) | ${b.concurrency} | ${b.samples}/MISSING | ${b.p50_ms} -> MISSING ms | ${b.p95_ms} -> MISSING ms | ${b.sql_calls_per_req} -> MISSING | ${b.errors}/MISSING |`,
    )
    continue
  }

  console.log(
    `| \`${b.name}\` (${b.mode}) | ${b.concurrency} | ${b.samples}/${c.samples} | ${b.p50_ms} -> ${c.p50_ms} ms (${pctDelta(b.p50_ms, c.p50_ms)}) | ${b.p95_ms} -> ${c.p95_ms} ms (${pctDelta(b.p95_ms, c.p95_ms)}) | ${b.sql_calls_per_req} -> ${c.sql_calls_per_req} (${pctDelta(b.sql_calls_per_req, c.sql_calls_per_req)}) | ${b.errors}/${c.errors} |`,
  )

  if (!Number.isInteger(b.samples) || b.samples <= 0 || !Number.isInteger(c.samples) || c.samples <= 0) {
    failures.push(`Invalid sample count for ${k}: baseline=${b.samples}, candidate=${c.samples}`)
  } else if (b.samples !== c.samples) {
    failures.push(`Sample count mismatch for ${k}: baseline=${b.samples}, candidate=${c.samples}`)
  }

  const bErr = Number(b.errors) || 0
  const cErr = Number(c.errors) || 0
  const bRate = b.samples > 0 ? bErr / b.samples : 0
  const cRate = c.samples > 0 ? cErr / c.samples : 0

  if (cErr > bErr || cRate > bRate) {
    failures.push(
      `Error rate regressed for ${k}: baseline=${bErr}/${b.samples} (${fmtRate(bErr, b.samples)}) -> candidate=${cErr}/${c.samples} (${fmtRate(cErr, c.samples)})`,
    )
  } else if (cErr > 0) {
    failures.push(`Candidate has non-zero errors for ${k}: ${cErr}/${c.samples} (${fmtRate(cErr, c.samples)})`)
  } else if (bErr !== cErr) {
    if (allowErrorImprovement && bErr > 0 && cErr === 0) {
      notes.push(
        `Error improvement accepted for ${k}: baseline=${bErr}/${b.samples} (${fmtRate(bErr, b.samples)}) -> candidate=0/${c.samples}`,
      )
    } else {
      failures.push(
        `Error count mismatch for ${k}: baseline=${bErr}/${b.samples} (${fmtRate(bErr, b.samples)}) vs candidate=${cErr}/${c.samples} (${fmtRate(cErr, c.samples)})`,
      )
    }
  }
}

if (notes.length > 0) {
  console.log('\nNotes:')
  for (const n of notes) {
    console.log(`- ${n}`)
  }
}

if (failures.length > 0) {
  console.error(`\nComparison FAILED (${failures.length} discrepancy/discrepancies):`)
  for (const f of failures) {
    console.error(`- ${f}`)
  }
  process.exit(1)
}
