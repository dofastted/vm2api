#!/usr/bin/env node
/**
 * WSL benchmark runner for vm2api panel read-path P0 optimizations (audit §5).
 *
 * Benchmarks four endpoints with real PG panel session auth:
 *   1. GET /api/panel/me
 *   2. GET /api/panel/api-keys (fresh hit + stale window)
 *   3. GET /api/panel/risk/aggregated-logs?since=2026-12-19T00:00:00.000Z&limit=50
 *   4. GET /api/panel/request-logs/req-perf-missing-debug-1  (missing from request_log_debug)
 *
 * Records p50/p95 latency (ms), error rate, cache status counts, and isolated
 * pg_stat_statements calls/req. Exits non-zero if any case breaches its error-rate
 * threshold or SQL isolation invariants.
 *
 * Recommended gateway env during benchmarking (stops background writers/dumps):
 *   KIN_BACKUP_DISABLED=1
 *   VM2API_DASHBOARD_AGGREGATOR_DISABLED=1
 *   KIN_RATE_CAP=100000
 *   DATABASE_URL=postgres://<dedicated_app_user>:<pass>@127.0.0.1:<port>/<db>
 *
 * Usage:
 *   node tools/bench/perf/pg-redis-inheritance/run.mjs \
 *     --base-url http://127.0.0.1:13809 \
 *     --pg-container vm2api-perf-pg \
 *     --pg-db vm2api \
 *     --pg-user vm2api \
 *     --pg-app-user vm2api_bench \
 *     --pg-app-name vm2api-gateway,vm2api-gateway-listen \
 *     --admin-user admin \
 *     --admin-pass testpass \
 *     --commit 7b38f1086 \
 *     --label baseline-pool24 \
 *     --out-dir /tmp/vm2api-pg-redis-perf/7b38f1086/pool24
 */

import { execFileSync } from 'node:child_process'
import { mkdirSync, writeFileSync } from 'node:fs'
import { networkInterfaces } from 'node:os'
import { join } from 'node:path'
import { performance } from 'node:perf_hooks'

function parsePositiveIntList(raw, flagName) {
  const parts = String(raw || '')
    .split(',')
    .map((s) => s.trim())
    .filter(Boolean)
  if (parts.length === 0) {
    throw new Error(`${flagName} must contain at least one positive integer`)
  }
  const nums = parts.map((p) => Number(p))
  if (nums.some((n) => !Number.isInteger(n) || n <= 0)) {
    throw new Error(`${flagName} contains invalid positive integer: ${raw}`)
  }
  return nums
}

function parseNonNegativeNumber(raw, flagName) {
  const n = Number(raw)
  if (!Number.isFinite(n) || n < 0) {
    throw new Error(`${flagName} must be a non-negative number, got: ${raw}`)
  }
  return n
}

function parsePositiveInt(raw, flagName) {
  const n = Number(raw)
  if (!Number.isInteger(n) || n <= 0) {
    throw new Error(`${flagName} must be a positive integer, got: ${raw}`)
  }
  return n
}

function parseArgs(argv) {
  const args = {
    baseUrl: process.env.VM2API_BASE_URL || 'http://127.0.0.1:13800',
    pgContainer: process.env.VM2API_PG_CONTAINER || 'vm2api-wsl-stack-postgres-test-1',
    pgDb: process.env.VM2API_PG_DB || 'vm2api',
    pgUser: process.env.VM2API_PG_USER || 'vm2api',
    pgAppUser: process.env.VM2API_PG_APP_USER || '',
    pgAppName: process.env.VM2API_PG_APP_NAME || '',
    adminUser: process.env.KIN_ADMIN_USER || 'admin',
    adminPass: process.env.KIN_ADMIN_PASSWORD || 'testpass',
    commit: 'unknown',
    label: 'run',
    outDir: '',
    fastSamples: 200,
    heavySamples: 48,
    fastConcurrencies: [1, 8],
    heavyConcurrencies: [1, 8, 16],
    staleWaves: 3,
    staleWaitMs: 5300,
    staleSettleMs: 500,
    maxErrorRate: 0,
    allowErrors: [],
    idleCalibrateMs: 62000,
    strictIsolation: true,
  }
  for (let i = 2; i < argv.length; i += 1) {
    const k = argv[i]
    if (k === '--no-strict-isolation') {
      args.strictIsolation = false
      continue
    }
    const v = argv[i + 1]
    if (v === undefined && k.startsWith('--')) {
      throw new Error(`Missing value for option ${k}`)
    }
    switch (k) {
      case '--base-url':
        args.baseUrl = v
        i += 1
        break
      case '--pg-container':
        args.pgContainer = v
        i += 1
        break
      case '--pg-loopback-port':
        args.pgLoopbackPort = parsePositiveInt(v, k)
        i += 1
        break
      case '--pg-db':
        args.pgDb = v
        i += 1
        break
      case '--pg-user':
        args.pgUser = v
        i += 1
        break
      case '--pg-app-user':
        args.pgAppUser = v
        i += 1
        break
      case '--pg-app-name':
        args.pgAppName = v
        i += 1
        break
      case '--admin-user':
        args.adminUser = v
        i += 1
        break
      case '--admin-pass':
        args.adminPass = v
        i += 1
        break
      case '--commit':
        args.commit = v
        i += 1
        break
      case '--label':
        args.label = v
        i += 1
        break
      case '--out-dir':
        args.outDir = v
        i += 1
        break
      case '--fast-samples':
        args.fastSamples = parsePositiveInt(v, '--fast-samples')
        i += 1
        break
      case '--heavy-samples':
        args.heavySamples = parsePositiveInt(v, '--heavy-samples')
        i += 1
        break
      case '--fast-concurrencies':
        args.fastConcurrencies = parsePositiveIntList(v, '--fast-concurrencies')
        i += 1
        break
      case '--heavy-concurrencies':
        args.heavyConcurrencies = parsePositiveIntList(v, '--heavy-concurrencies')
        i += 1
        break
      case '--stale-waves':
        args.staleWaves = parsePositiveInt(v, '--stale-waves')
        i += 1
        break
      case '--stale-wait-ms':
        args.staleWaitMs = parsePositiveInt(v, '--stale-wait-ms')
        i += 1
        break
      case '--stale-settle-ms':
        args.staleSettleMs = parseNonNegativeNumber(v, '--stale-settle-ms')
        i += 1
        break
      case '--max-error-rate':
        args.maxErrorRate = parseNonNegativeNumber(v, '--max-error-rate')
        if (args.maxErrorRate > 1) {
          throw new Error(`--max-error-rate must be between 0 and 1, got: ${v}`)
        }
        i += 1
        break
      case '--allow-errors':
        args.allowErrors = v
          .split(',')
          .map((s) => s.trim())
          .filter(Boolean)
        i += 1
        break
      case '--idle-calibrate-ms':
        args.idleCalibrateMs = parseNonNegativeNumber(v, '--idle-calibrate-ms')
        i += 1
        break
      default:
        throw new Error(`Unknown argument: ${k}`)
    }
  }
  // Keep the Docker socket out of a network-isolated benchmark container.
  // The runner resets SQL statistics, so never infer this mode from the environment.
  if (args.pgLoopbackPort) {
    const interfaces = Object.values(networkInterfaces()).flat()
    if (
      args.pgLoopbackPort > 65535 ||
      argv.includes('--pg-container') ||
      !argv.includes('--pg-db') ||
      !args.pgAppUser ||
      args.pgAppUser === args.pgUser ||
      new URL(args.baseUrl).hostname !== '127.0.0.1' ||
      interfaces.some((n) => !n.internal)
    ) {
      throw new Error('--pg-loopback-port requires an isolated loopback network, explicit DB and dedicated app role')
    }
  }
  if (!args.outDir) {
    args.outDir = `/tmp/vm2api-pg-redis-perf/${args.commit}/${args.label}`
  }
  return args
}

function sqlLiteral(value) {
  return `'${String(value).replace(/'/g, "''")}'`
}

function psql(args, sql) {
  const flags = ['-X', '-U', args.pgUser, '-d', args.pgDb, '-At', '-F', '\t', '-c', sql]
  const command = args.pgLoopbackPort
    ? ['psql', '-h', '127.0.0.1', '-p', String(args.pgLoopbackPort), ...flags]
    : ['docker', 'exec', args.pgContainer, 'psql', ...flags]
  return execFileSync(command[0], command.slice(1), { encoding: 'utf8' }).trim()
}

function resetPgStats(args) {
  psql(args, 'SELECT pg_stat_statements_reset();')
}

function parseAllowedAppNames(raw) {
  return String(raw || '')
    .split(',')
    .map((s) => s.trim())
    .filter(Boolean)
}

function auditPgActivity(args, effectiveAppUser, allowedAppNames, phaseLabel) {
  const raw = psql(
    args,
    `SELECT pid, COALESCE(usename, ''), COALESCE(application_name, ''), COALESCE(state, ''),
            LEFT(regexp_replace(COALESCE(query, ''), E'[\\n\\r\\t]+', ' ', 'g'), 140)
     FROM pg_stat_activity
     WHERE datname = current_database()
       AND pid <> pg_backend_pid()
       AND backend_type = 'client backend'
     ORDER BY pid;`,
  )
  const sessions = []
  const violations = []
  for (const line of raw.split('\n')) {
    if (!line.trim()) continue
    const [pid, usename, appName, state, ...qParts] = line.split('\t')
    const session = {
      pid: Number(pid),
      usename,
      application_name: appName,
      state,
      query: qParts.join('\t'),
    }
    sessions.push(session)
    if (usename === effectiveAppUser) {
      if (allowedAppNames.length > 0 && !allowedAppNames.includes(appName)) {
        violations.push(
          `[${phaseLabel}] Unexpected application_name="${appName}" for app role "${effectiveAppUser}" (pid=${pid}, allowed=${allowedAppNames.join(',')})`,
        )
      }
    } else if (usename !== args.pgUser) {
      violations.push(
        `[${phaseLabel}] Foreign DB role "${usename}" (app="${appName}", state="${state}", pid=${pid}) connected to benchmark database "${args.pgDb}"`,
      )
    }
  }
  return { sessions, violations }
}

function snapshotPgStatsRaw(args, effectiveAppUser) {
  const raw = psql(
    args,
    `SELECT s.queryid::text, s.calls, round(s.total_exec_time::numeric, 3),
            regexp_replace(s.query, E'[\\n\\r\\t]+', ' ', 'g')
     FROM pg_stat_statements s
     JOIN pg_database d ON d.oid = s.dbid
     JOIN pg_roles r ON r.oid = s.userid
     WHERE d.datname = current_database()
       AND r.rolname = ${sqlLiteral(effectiveAppUser)}
       AND s.query NOT LIKE '%pg_stat_statements%'
       AND s.query NOT LIKE 'SET %'
       AND s.query NOT LIKE 'SHOW %'
     ORDER BY s.calls DESC, s.total_exec_time DESC;`,
  )
  const rows = []
  for (const line of raw.split('\n')) {
    if (!line.trim()) continue
    const [queryid, callsStr, execMsStr, ...qParts] = line.split('\t')
    const calls = Number(callsStr) || 0
    const totalExecMs = Number(execMsStr) || 0
    const query = qParts.join('\t').slice(0, 260)
    rows.push({ queryid, calls, totalExecMs, query })
  }
  return rows
}

function mergePgStatRows(rowLists) {
  const byId = new Map()
  for (const rows of rowLists) {
    for (const r of rows) {
      const prev = byId.get(r.queryid)
      if (prev) {
        prev.calls += r.calls
        prev.totalExecMs = Number((prev.totalExecMs + r.totalExecMs).toFixed(3))
      } else {
        byId.set(r.queryid, { ...r })
      }
    }
  }
  return Array.from(byId.values()).sort((a, b) => b.calls - a.calls || b.totalExecMs - a.totalExecMs)
}

function partitionPgStats(rows, idleBgMap, elapsedMs, sampleCount, caseLabel) {
  const requestRows = []
  const excludedBgRows = []
  const violations = []
  let requestTotalCalls = 0
  let excludedBgCalls = 0
  let rawTotalCalls = 0
  const elapsedSec = Math.max(elapsedMs / 1000, 1)

  for (const r of rows) {
    rawTotalCalls += r.calls
    if (r.query.includes('vm2api_dump_cur')) {
      violations.push(
        `[${caseLabel}] Backup dump cursor (vm2api_dump_cur) observed during measurement (${r.calls} calls); disable backup_schedule in settings (or seed.sql) and set KIN_BACKUP_DISABLED=1`,
      )
    }
    const bgEntry = idleBgMap.get(r.queryid)
    if (bgEntry) {
      const maxExpectedBg = Math.max(4, Math.ceil(bgEntry.ratePerSec * elapsedSec * 3) + 4)
      if (r.calls > maxExpectedBg && r.calls >= Math.max(2, Math.ceil(sampleCount * 0.5))) {
        violations.push(
          `[${caseLabel}] Idle background queryid=${r.queryid} scaled with request count (calls=${r.calls}, maxExpectedBg=${maxExpectedBg}, samples=${sampleCount}): ${r.query}`,
        )
        requestRows.push(r)
        requestTotalCalls += r.calls
      } else {
        excludedBgRows.push(r)
        excludedBgCalls += r.calls
      }
    } else {
      requestRows.push(r)
      requestTotalCalls += r.calls
    }
  }

  return {
    totalCalls: requestTotalCalls,
    rawTotalCalls,
    excludedBgCalls,
    topQueries: requestRows.slice(0, 16),
    excludedBgQueries: excludedBgRows.slice(0, 16),
    violations,
  }
}

function isErrorAllowedForCase(allowErrors, name, mode, concurrency) {
  if (!allowErrors || allowErrors.length === 0) return false
  const exactPipe = `${name}|${mode}|${concurrency}`
  const exactColon = `${name}:${mode}:${concurrency}`
  const nameConc = `${name}:${concurrency}`
  for (const spec of allowErrors) {
    if (spec === '*' || spec === name || spec === exactPipe || spec === exactColon || spec === nameConc) {
      return true
    }
  }
  return false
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

function summarize(name, path, mode, concurrency, samples, pgStats, elapsedMs, args) {
  const durations = samples.map((s) => s.ms).sort((a, b) => a - b)
  const errors = samples.filter((s) => !s.ok).length
  const errorRate = samples.length ? Number((errors / samples.length).toFixed(6)) : 1
  const expectedErrorsAllowed = isErrorAllowedForCase(args.allowErrors, name, mode, concurrency)
  const thresholdPassed = samples.length > 0 && (expectedErrorsAllowed || errorRate <= args.maxErrorRate)
  const cacheStatuses = {}
  for (const s of samples) {
    const key = s.cacheStatus || 'none'
    cacheStatuses[key] = (cacheStatuses[key] || 0) + 1
  }
  const meanMs = durations.length ? Number((durations.reduce((a, b) => a + b, 0) / durations.length).toFixed(3)) : 0
  const sqlPerReq = samples.length ? Number((pgStats.totalCalls / samples.length).toFixed(3)) : 0
  return {
    name,
    path,
    mode,
    concurrency,
    samples: samples.length,
    errors,
    error_rate: errorRate,
    expected_errors_allowed: expectedErrorsAllowed,
    threshold_passed: thresholdPassed,
    elapsed_ms: Number(elapsedMs.toFixed(1)),
    p50_ms: percentile(durations, 50),
    p95_ms: percentile(durations, 95),
    mean_ms: meanMs,
    max_ms: durations.length ? durations[durations.length - 1] : 0,
    sql_calls_total: pgStats.totalCalls,
    sql_calls_per_req: sqlPerReq,
    sql_calls_raw_total: pgStats.rawTotalCalls,
    sql_calls_background_excluded: pgStats.excludedBgCalls,
    cache_statuses: cacheStatuses,
    top_queries: pgStats.topQueries,
    excluded_background_queries: pgStats.excludedBgQueries,
  }
}

async function main() {
  const args = parseArgs(process.argv)
  mkdirSync(args.outDir, { recursive: true })

  const effectiveAppUser = args.pgAppUser || args.pgUser
  const allowedAppNames = parseAllowedAppNames(args.pgAppName)
  if (!args.pgAppUser) {
    console.warn(
      `[warn] --pg-app-user not specified; filtering pg_stat_statements by runner role "${args.pgUser}". For strict isolation, run gateway under a dedicated DB role and pass --pg-app-user.`,
    )
  }

  // Verify pg_stat_statements is ready and target role exists.
  psql(args, 'CREATE EXTENSION IF NOT EXISTS pg_stat_statements;')
  const roleExists = psql(args, `SELECT 1 FROM pg_roles WHERE rolname = ${sqlLiteral(effectiveAppUser)};`)
  if (roleExists !== '1') {
    throw new Error(`PostgreSQL role "${effectiveAppUser}" does not exist in ${args.pgContainer}`)
  }

  const token = await loginPanelSession(args)
  // Bind the 500 seeded admin keys to the logged-in admin's real users.id so
  // /api/panel/api-keys returns 500 enriched keys + pool bindings (not an empty list).
  psql(
    args,
    `UPDATE api_keys
     SET user_id = (SELECT id FROM users WHERE LOWER(username) = LOWER(${sqlLiteral(args.adminUser)}) AND deleted_at IS NULL LIMIT 1)
     WHERE user_id = 'perf-user-0001';`,
  )

  const isolationViolations = []
  const activityAudit = auditPgActivity(args, effectiveAppUser, allowedAppNames, 'pre-calibration')
  isolationViolations.push(...activityAudit.violations)

  // Calibrate server-internal idle background queries (e.g., rust_topology_syncer,
  // JobRunner settings pollers) that share the same PG role/pool inside kin-gateway.
  const idleBgMap = new Map()
  const idleBgList = []
  if (args.idleCalibrateMs > 0) {
    console.log(
      `[${args.label}] Calibrating idle background SQL for ${args.idleCalibrateMs}ms (role=${effectiveAppUser})...`,
    )
    resetPgStats(args)
    await sleep(args.idleCalibrateMs)
    const idleRows = snapshotPgStatsRaw(args, effectiveAppUser)
    const calibrateSec = args.idleCalibrateMs / 1000
    for (const r of idleRows) {
      if (r.query.includes('vm2api_dump_cur')) {
        isolationViolations.push(
          `[idle-calibration] Backup dump cursor (vm2api_dump_cur) active during idle window; disable backup_schedule in settings (or seed.sql) and set KIN_BACKUP_DISABLED=1`,
        )
      }
      const entry = {
        queryid: r.queryid,
        calls: r.calls,
        ratePerSec: Number((r.calls / calibrateSec).toFixed(4)),
        query: r.query,
      }
      idleBgMap.set(r.queryid, entry)
      idleBgList.push(entry)
    }
    console.log(
      `[${args.label}] Idle calibration captured ${idleBgList.length} background queryid(s) (${idleBgList.reduce((a, b) => a + b.calls, 0)} calls in ${calibrateSec}s).`,
    )
  }

  const results = []
  const rawLines = []

  const cases = [
    {
      name: 'me',
      path: '/api/panel/me',
      samples: args.fastSamples,
      mode: 'hot',
      concurrencies: args.fastConcurrencies,
    },
    {
      name: 'api-keys-hot',
      path: '/api/panel/api-keys',
      primePath: '/api/panel/api-keys?refresh=1',
      samples: args.fastSamples,
      mode: 'hot',
      concurrencies: args.fastConcurrencies,
    },
    {
      name: 'risk-aggregated-logs',
      path: '/api/panel/risk/aggregated-logs?since=2026-12-19T00:00:00.000Z&limit=50',
      samples: args.heavySamples,
      mode: 'live',
      concurrencies: args.heavyConcurrencies,
    },
    {
      name: 'request-logs-missing-debug',
      path: '/api/panel/request-logs/req-perf-missing-debug-1',
      samples: args.heavySamples,
      mode: 'live',
      concurrencies: args.heavyConcurrencies,
    },
  ]

  for (const c of cases) {
    for (const concurrency of c.concurrencies) {
      const caseLabel = `${c.name}|${c.mode}|${concurrency}`
      // Warmup (and prime fresh cache for hot-cache cases so the measured window starts fresh)
      await runFixedPool(args.baseUrl, c.path, token, Math.min(8, concurrency * 2), concurrency)
      if (c.primePath) {
        const prime = await fetchOne(args.baseUrl, c.primePath, token)
        if (!prime.ok) {
          throw new Error(
            `${c.name} prime request (${c.primePath}) failed with status ${prime.status}: ${prime.errMsg || ''}`,
          )
        }
      }
      const preAudit = auditPgActivity(args, effectiveAppUser, allowedAppNames, caseLabel)
      isolationViolations.push(...preAudit.violations)
      resetPgStats(args)
      const t0 = performance.now()
      const samples = await runFixedPool(args.baseUrl, c.path, token, c.samples, concurrency)
      const elapsedMs = performance.now() - t0
      const rawRows = snapshotPgStatsRaw(args, effectiveAppUser)
      const pgStats = partitionPgStats(rawRows, idleBgMap, elapsedMs, samples.length, caseLabel)
      isolationViolations.push(...pgStats.violations)
      const summary = summarize(c.name, c.path, c.mode, concurrency, samples, pgStats, elapsedMs, args)
      results.push(summary)
      for (const s of samples) {
        rawLines.push(JSON.stringify({ case: c.name, mode: c.mode, concurrency, ...s }))
      }
      console.log(
        `[${args.label}] ${c.name} (${c.mode}, c=${concurrency}): n=${summary.samples} err=${summary.errors} p50=${summary.p50_ms}ms p95=${summary.p95_ms}ms sql/req=${summary.sql_calls_per_req} (bg_excl=${summary.sql_calls_background_excluded})`,
      )
    }
  }

  // Stale-window benchmark for /api/panel/api-keys (5s fresh TTL, 15s hard TTL).
  for (const concurrency of args.fastConcurrencies) {
    const caseLabel = `api-keys-stale|stale|${concurrency}`
    const staleSamples = []
    const waveRowLists = []
    let totalWaveElapsedMs = 0
    // Prime fresh cache once before timing waves.
    const prime = await fetchOne(args.baseUrl, '/api/panel/api-keys?refresh=1', token)
    if (!prime.ok) {
      throw new Error(`api-keys prime request failed with status ${prime.status}: ${prime.errMsg || ''}`)
    }
    for (let wave = 0; wave < args.staleWaves; wave += 1) {
      await sleep(args.staleWaitMs)
      const preAudit = auditPgActivity(args, effectiveAppUser, allowedAppNames, `${caseLabel}#w${wave + 1}`)
      isolationViolations.push(...preAudit.violations)
      resetPgStats(args)
      const t0 = performance.now()
      const waveSamples = await Promise.all(
        Array.from({ length: concurrency }, () => fetchOne(args.baseUrl, '/api/panel/api-keys', token)),
      )
      staleSamples.push(...waveSamples)
      // Give background refresh time to settle so its SQL calls are captured accurately.
      if (args.staleSettleMs > 0) {
        await sleep(args.staleSettleMs)
      }
      totalWaveElapsedMs += performance.now() - t0
      waveRowLists.push(snapshotPgStatsRaw(args, effectiveAppUser))
    }
    const mergedRows = mergePgStatRows(waveRowLists)
    const pgStats = partitionPgStats(mergedRows, idleBgMap, totalWaveElapsedMs, staleSamples.length, caseLabel)
    isolationViolations.push(...pgStats.violations)
    const summary = summarize(
      'api-keys-stale',
      '/api/panel/api-keys',
      'stale',
      concurrency,
      staleSamples,
      pgStats,
      totalWaveElapsedMs,
      args,
    )
    results.push(summary)
    for (const s of staleSamples) {
      rawLines.push(JSON.stringify({ case: 'api-keys-stale', mode: 'stale', concurrency, ...s }))
    }
    console.log(
      `[${args.label}] api-keys-stale (stale, c=${concurrency}): n=${summary.samples} err=${summary.errors} p50=${summary.p50_ms}ms p95=${summary.p95_ms}ms sql/req=${summary.sql_calls_per_req} (bg_excl=${summary.sql_calls_background_excluded}) cache=${JSON.stringify(summary.cache_statuses)}`,
    )
  }

  const thresholdViolations = []
  for (const r of results) {
    if (!r.threshold_passed) {
      thresholdViolations.push(
        `Case ${r.name}|${r.mode}|${r.concurrency} failed error threshold: errors=${r.errors}/${r.samples} (rate=${(r.error_rate * 100).toFixed(2)}% > max=${(args.maxErrorRate * 100).toFixed(2)}%)`,
      )
    }
  }

  const uniqueIsolationViolations = Array.from(new Set(isolationViolations))
  const passed = thresholdViolations.length === 0 && (!args.strictIsolation || uniqueIsolationViolations.length === 0)

  const outSummary = {
    commit: args.commit,
    label: args.label,
    timestamp: new Date().toISOString(),
    baseUrl: args.baseUrl,
    passed,
    config: {
      pgDb: args.pgDb,
      pgLoopbackPort: args.pgLoopbackPort,
      pgUser: args.pgUser,
      pgAppUser: effectiveAppUser,
      pgAppName: allowedAppNames,
      fastSamples: args.fastSamples,
      heavySamples: args.heavySamples,
      fastConcurrencies: args.fastConcurrencies,
      heavyConcurrencies: args.heavyConcurrencies,
      staleWaves: args.staleWaves,
      staleWaitMs: args.staleWaitMs,
      staleSettleMs: args.staleSettleMs,
      maxErrorRate: args.maxErrorRate,
      allowErrors: args.allowErrors,
      idleCalibrateMs: args.idleCalibrateMs,
      strictIsolation: args.strictIsolation,
    },
    sql_isolation: {
      db: args.pgDb,
      app_user: effectiveAppUser,
      app_user_isolated: Boolean(args.pgAppUser && args.pgAppUser !== args.pgUser),
      app_name_filter: allowedAppNames,
      per_case_reset: true,
      idle_calibrate_ms: args.idleCalibrateMs,
      idle_background_queries: idleBgList,
      active_sessions_pre_calibration: activityAudit.sessions,
    },
    threshold_violations: thresholdViolations,
    isolation_violations: uniqueIsolationViolations,
    results,
  }
  writeFileSync(join(args.outDir, 'summary.json'), `${JSON.stringify(outSummary, null, 2)}\n`)
  writeFileSync(join(args.outDir, 'samples.jsonl'), `${rawLines.join('\n')}\n`)
  console.log(`Saved results to ${args.outDir}/summary.json (passed=${passed})`)

  if (!passed) {
    console.error('\nBenchmark run FAILED validation:')
    for (const v of thresholdViolations) {
      console.error(`  [threshold] ${v}`)
    }
    if (args.strictIsolation) {
      for (const v of uniqueIsolationViolations) {
        console.error(`  [isolation] ${v}`)
      }
    }
    process.exit(1)
  }
}

main().catch((err) => {
  console.error(err)
  process.exit(1)
})
