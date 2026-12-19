#!/usr/bin/env node
/**
 * WSL benchmark runner for vm2api panel read-path P0 optimizations (audit §5).
 *
 * Benchmarks four endpoints with real PG panel session auth at concurrency 1 and 8:
 *   1. GET /api/panel/me
 *   2. GET /api/panel/api-keys (fresh hit + stale window)
 *   3. GET /api/panel/risk/aggregated-logs?since=2026-12-19T00:00:00.000Z&limit=50
 *   4. GET /api/panel/request-logs/req-perf-missing-debug-1  (missing from request_log_debug)
 *
 * Records p50/p95 latency (ms), error rate, cache status counts, and pg_stat_statements calls/req.
 *
 * Usage:
 *   node scripts/perf/pg-redis-inheritance/run.mjs \
 *     --base-url http://127.0.0.1:13800 \
 *     --pg-container vm2api-wsl-stack-postgres-test-1 \
 *     --pg-db vm2api \
 *     --pg-user vm2api \
 *     --admin-user admin \
 *     --admin-pass testpass \
 *     --commit b16f6da79 \
 *     --label baseline \
 *     --out-dir /tmp/vm2api-pg-redis-perf/b16f6da79/run1
 */

import { execFileSync } from 'node:child_process'
import { mkdirSync, writeFileSync } from 'node:fs'
import { join } from 'node:path'
import { performance } from 'node:perf_hooks'

function parseArgs(argv) {
  const args = {
    baseUrl: process.env.VM2API_BASE_URL || 'http://127.0.0.1:13800',
    pgContainer: process.env.VM2API_PG_CONTAINER || 'vm2api-wsl-stack-postgres-test-1',
    pgDb: process.env.VM2API_PG_DB || 'vm2api',
    pgUser: process.env.VM2API_PG_USER || 'vm2api',
    adminUser: process.env.KIN_ADMIN_USER || 'admin',
    adminPass: process.env.KIN_ADMIN_PASSWORD || 'testpass',
    commit: 'unknown',
    label: 'run',
    outDir: '',
    fastSamples: 200,
    heavySamples: 48,
    staleWaves: 3,
    staleWaitMs: 5300,
  }
  for (let i = 2; i < argv.length; i += 1) {
    const k = argv[i]
    const v = argv[i + 1]
    if (!v && k.startsWith('--')) continue
    switch (k) {
      case '--base-url': args.baseUrl = v; i += 1; break
      case '--pg-container': args.pgContainer = v; i += 1; break
      case '--pg-db': args.pgDb = v; i += 1; break
      case '--pg-user': args.pgUser = v; i += 1; break
      case '--admin-user': args.adminUser = v; i += 1; break
      case '--admin-pass': args.adminPass = v; i += 1; break
      case '--commit': args.commit = v; i += 1; break
      case '--label': args.label = v; i += 1; break
      case '--out-dir': args.outDir = v; i += 1; break
      case '--fast-samples': args.fastSamples = Number(v); i += 1; break
      case '--heavy-samples': args.heavySamples = Number(v); i += 1; break
      case '--stale-waves': args.staleWaves = Number(v); i += 1; break
      case '--stale-wait-ms': args.staleWaitMs = Number(v); i += 1; break
      default: break
    }
  }
  if (!args.outDir) {
    args.outDir = `/tmp/vm2api-pg-redis-perf/${args.commit}/${args.label}`
  }
  return args
}

function psql(args, sql) {
  return execFileSync(
    'docker',
    ['exec', args.pgContainer, 'psql', '-U', args.pgUser, '-d', args.pgDb, '-At', '-F', '\t', '-c', sql],
    { encoding: 'utf8' },
  ).trim()
}

function resetPgStats(args) {
  psql(args, 'SELECT pg_stat_statements_reset();')
}

function snapshotPgStats(args) {
  const raw = psql(
    args,
    `SELECT calls, round(total_exec_time::numeric, 3), regexp_replace(query, E'[\\n\\r\\t]+', ' ', 'g')
     FROM pg_stat_statements s
     JOIN pg_database d ON d.oid = s.dbid
     WHERE d.datname = current_database()
       AND query NOT LIKE '%pg_stat_statements%'
       AND query NOT LIKE 'SET %'
       AND query NOT LIKE 'SHOW %'
     ORDER BY calls DESC, total_exec_time DESC;`,
  )
  const rows = []
  let totalCalls = 0
  for (const line of raw.split('\n')) {
    if (!line.trim()) continue
    const [callsStr, execMsStr, ...qParts] = line.split('\t')
    const calls = Number(callsStr) || 0
    const totalExecMs = Number(execMsStr) || 0
    const query = qParts.join('\t').slice(0, 220)
    totalCalls += calls
    rows.push({ calls, totalExecMs, query })
  }
  return { totalCalls, topQueries: rows.slice(0, 12) }
}

function percentile(sorted, p) {
  if (sorted.length === 0) return 0
  const idx = Math.min(sorted.length - 1, Math.max(0, Math.ceil((p / 100) * sorted.length) - 1))
  return Number(sorted[idx].toFixed(3))
}

async function loginPanelSession(args) {
  const res = await fetch(`${args.baseUrl}/api/panel/login`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ username: args.adminUser, password: args.adminPass }),
  })
  const data = await res.json()
  if (!res.ok || !data?.token) {
    throw new Error(`panel login failed (${res.status}): ${JSON.stringify(data)}`)
  }
  return data.token
}

async function fetchOne(baseUrl, path, token) {
  const t0 = performance.now()
  let status = 0
  let cacheStatus = ''
  let bytes = 0
  let ok = false
  let errMsg = null
  try {
    const res = await fetch(`${baseUrl}${path}`, {
      headers: { 'x-panel-token': token },
    })
    status = res.status
    cacheStatus = res.headers.get('x-snapshot-cache') || ''
    const buf = await res.arrayBuffer()
    bytes = buf.byteLength
    ok = status >= 200 && status < 300
  } catch (err) {
    errMsg = String(err)
  }
  const ms = Number((performance.now() - t0).toFixed(3))
  return { ms, status, cacheStatus, bytes, ok, errMsg }
}

async function runFixedPool(baseUrl, path, token, totalRequests, concurrency) {
  const samples = []
  let issued = 0
  async function worker() {
    while (true) {
      const idx = issued
      issued += 1
      if (idx >= totalRequests) return
      const s = await fetchOne(baseUrl, path, token)
      samples.push(s)
    }
  }
  const workers = Array.from({ length: concurrency }, () => worker())
  await Promise.all(workers)
  return samples
}

async function sleep(ms) {
  await new Promise((r) => setTimeout(r, ms))
}

function summarize(name, path, mode, concurrency, samples, pgStats) {
  const durations = samples.map((s) => s.ms).sort((a, b) => a - b)
  const errors = samples.filter((s) => !s.ok).length
  const cacheStatuses = {}
  for (const s of samples) {
    const key = s.cacheStatus || 'none'
    cacheStatuses[key] = (cacheStatuses[key] || 0) + 1
  }
  const meanMs = durations.length
    ? Number((durations.reduce((a, b) => a + b, 0) / durations.length).toFixed(3))
    : 0
  const sqlPerReq = samples.length
    ? Number((pgStats.totalCalls / samples.length).toFixed(3))
    : 0
  return {
    name,
    path,
    mode,
    concurrency,
    samples: samples.length,
    errors,
    p50_ms: percentile(durations, 50),
    p95_ms: percentile(durations, 95),
    mean_ms: meanMs,
    max_ms: durations.length ? durations[durations.length - 1] : 0,
    sql_calls_total: pgStats.totalCalls,
    sql_calls_per_req: sqlPerReq,
    cache_statuses: cacheStatuses,
    top_queries: pgStats.topQueries,
  }
}

async function main() {
  const args = parseArgs(process.argv)
  mkdirSync(args.outDir, { recursive: true })

  // Verify pg_stat_statements is ready.
  psql(args, 'CREATE EXTENSION IF NOT EXISTS pg_stat_statements;')

  const token = await loginPanelSession(args)
  // Bind the 500 seeded admin keys to the logged-in admin's real users.id so
  // /api/panel/api-keys returns 500 enriched keys + pool bindings (not an empty list).
  psql(
    args,
    `UPDATE api_keys
     SET user_id = (SELECT id FROM users WHERE LOWER(username) = LOWER('${args.adminUser.replace(/'/g, "''")}') AND deleted_at IS NULL LIMIT 1)
     WHERE user_id = 'perf-user-0001';`,
  )
  const results = []
  const rawLines = []

  const cases = [
    { name: 'me', path: '/api/panel/me', samples: args.fastSamples, mode: 'hot' },
    { name: 'api-keys-hot', path: '/api/panel/api-keys', samples: args.fastSamples, mode: 'hot' },
    {
      name: 'risk-aggregated-logs',
      path: '/api/panel/risk/aggregated-logs?since=2026-12-19T00:00:00.000Z&limit=50',
      samples: args.heavySamples,
      mode: 'live',
    },
    {
      name: 'request-logs-missing-debug',
      path: '/api/panel/request-logs/req-perf-missing-debug-1',
      samples: args.heavySamples,
      mode: 'live',
    },
  ]

  for (const c of cases) {
    for (const concurrency of [1, 8]) {
      // Warmup
      await runFixedPool(args.baseUrl, c.path, token, Math.min(8, concurrency * 2), concurrency)
      resetPgStats(args)
      const samples = await runFixedPool(args.baseUrl, c.path, token, c.samples, concurrency)
      const pgStats = snapshotPgStats(args)
      const summary = summarize(c.name, c.path, c.mode, concurrency, samples, pgStats)
      results.push(summary)
      for (const s of samples) {
        rawLines.push(JSON.stringify({ case: c.name, mode: c.mode, concurrency, ...s }))
      }
      console.log(
        `[${args.label}] ${c.name} (${c.mode}, c=${concurrency}): n=${summary.samples} err=${summary.errors} p50=${summary.p50_ms}ms p95=${summary.p95_ms}ms sql/req=${summary.sql_calls_per_req}`,
      )
    }
  }

  // Stale-window benchmark for /api/panel/api-keys (5s fresh TTL, 15s hard TTL).
  for (const concurrency of [1, 8]) {
    const staleSamples = []
    let staleSqlTotal = 0
    let lastTopQueries = []
    // Prime fresh cache once before timing waves.
    await fetchOne(args.baseUrl, '/api/panel/api-keys?refresh=1', token)
    for (let wave = 0; wave < args.staleWaves; wave += 1) {
      await sleep(args.staleWaitMs)
      resetPgStats(args)
      const waveSamples = await Promise.all(
        Array.from({ length: concurrency }, () =>
          fetchOne(args.baseUrl, '/api/panel/api-keys', token),
        ),
      )
      staleSamples.push(...waveSamples)
      // Give background refresh time to settle so its SQL calls are captured accurately.
      await sleep(500)
      const waveStats = snapshotPgStats(args)
      staleSqlTotal += waveStats.totalCalls
      lastTopQueries = waveStats.topQueries
    }
    const pgStats = { totalCalls: staleSqlTotal, topQueries: lastTopQueries }
    const summary = summarize(
      'api-keys-stale',
      '/api/panel/api-keys',
      'stale',
      concurrency,
      staleSamples,
      pgStats,
    )
    results.push(summary)
    for (const s of staleSamples) {
      rawLines.push(JSON.stringify({ case: 'api-keys-stale', mode: 'stale', concurrency, ...s }))
    }
    console.log(
      `[${args.label}] api-keys-stale (stale, c=${concurrency}): n=${summary.samples} err=${summary.errors} p50=${summary.p50_ms}ms p95=${summary.p95_ms}ms sql/req=${summary.sql_calls_per_req} cache=${JSON.stringify(summary.cache_statuses)}`,
    )
  }

  const outSummary = {
    commit: args.commit,
    label: args.label,
    timestamp: new Date().toISOString(),
    baseUrl: args.baseUrl,
    results,
  }
  writeFileSync(join(args.outDir, 'summary.json'), JSON.stringify(outSummary, null, 2) + '\n')
  writeFileSync(join(args.outDir, 'samples.jsonl'), rawLines.join('\n') + '\n')
  console.log(`Saved results to ${args.outDir}/summary.json`)
}

main().catch((err) => {
  console.error(err)
  process.exit(1)
})
