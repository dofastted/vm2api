#!/usr/bin/env node
/**
 * Live WSL verification, regression & load benchmark for `GET /api/panel/usage-logs/stream` SSE.
 *
 * Strictly asserts (exits non-zero on ANY failure):
 *   1. Contract & Resume:
 *      - SSE headers, `: connected` preamble, real HTTP 200 inference (zero 4xx/5xx),
 *        in-flight -> completed upsert, field-for-field parity with `GET /api/panel/usage-logs`.
 *      - Disconnect + `?after=` resume: 5/5 replayed, 0 duplicates, 0 missed.
 *      - HTTP 409 `snapshot_required` cases strictly return ONLY `{"ok":false,"code":"snapshot_required"}`.
 *   2. Per-connection load benchmark (1 / 20 / 100 subscribers @ 100 req/s steady + 500 req/s burst):
 *      - Measures completion-to-SSE latency for EVERY subscriber connection (per-conn p50/p95 + pooled p50/p95/p99).
 *      - Asserts 0 HTTP errors, 0 missed frames, 0 duplicate completed frames on EVERY connection.
 *      - Counts real PostgreSQL SQL executions via `pg_stat_statements` (reset before each scenario).
 *   3. Regression scenarios:
 *      - Dual-instance (`--peer-base`): write on Instance A, verify 100% SSE delivery on Instance B
 *        (including full dual-instance load if `--dual-subscribers` configured).
 *      - Fault injection (Redis watermark gap): inject unprovable Redis seq jump, verify subscriber
 *        receives `event: snapshot_required` and old cursor returns HTTP 409.
 *      - Revocation & tenant key transfer: transfer tenant API key A -> B and revoke/logout session;
 *        assert 0 leaked rows after revocation (live & replay).
 */

import fs from 'node:fs'
import path from 'node:path'
import { execFileSync } from 'node:child_process'

function parseArgs(argv) {
  const args = {
    base: process.env.VM2API_BASE_URL || 'http://127.0.0.1:13800',
    peerBase: process.env.VM2API_PEER_BASE_URL || '',
    apiKey: process.env.KIN_API_KEY || '',
    pgUrl: process.env.DATABASE_URL || '',
    pgContainer: process.env.VM2API_PG_CONTAINER || 'vm2api-wsl-stack-postgres-test-1',
    pgUser: process.env.VM2API_PG_USER || 'vm2api',
    pgAppUser: process.env.VM2API_PG_APP_USER || '',
    pgAppName: process.env.VM2API_PG_APP_NAME || '',
    pgDb: process.env.VM2API_PG_DB || 'vm2api',
    idleCalibrateMs: process.env.VM2API_IDLE_CALIBRATE_MS ? Number(process.env.VM2API_IDLE_CALIBRATE_MS) : 5000,
    redisContainer: process.env.VM2API_REDIS_CONTAINER || 'vm2api-wsl-stack-redis-test-1',
    redisPrefix: process.env.VM2API_REDIS_KEY_PREFIX || 'wslstack:',
    pid: process.env.VM2API_PID ? Number(process.env.VM2API_PID) : null,
    peerPid: process.env.VM2API_PEER_PID ? Number(process.env.VM2API_PEER_PID) : null,
    internalToken: process.env.KIN_INTERNAL_TOKEN || '',
    out: process.env.PERF_OUT || '/tmp/vm2api-pg-redis-perf/stream-summary.json',
    steadyRate: 100,
    steadySec: 8,
    burstRate: 500,
    burstSec: 2,
    subscriberCounts: [1, 20, 100],
    dualSubscribers: 20,
    model: 'claude-sonnet-4-6',
  }
  for (let i = 2; i < argv.length; i++) {
    const k = argv[i]
    const v = argv[i + 1]
    if (k === '--base') {
      args.base = v
      i++
    } else if (k === '--peer-base') {
      args.peerBase = v
      i++
    } else if (k === '--api-key') {
      args.apiKey = v
      i++
    } else if (k === '--pg-url') {
      args.pgUrl = v
      i++
    } else if (k === '--pg-container') {
      args.pgContainer = v
      i++
    } else if (k === '--pg-user') {
      args.pgUser = v
      i++
    } else if (k === '--pg-app-user') {
      args.pgAppUser = v
      i++
    } else if (k === '--pg-app-name') {
      args.pgAppName = v
      i++
    } else if (k === '--pg-db') {
      args.pgDb = v
      i++
    } else if (k === '--idle-calibrate-ms') {
      args.idleCalibrateMs = Number(v)
      i++
    } else if (k === '--redis-container') {
      args.redisContainer = v
      i++
    } else if (k === '--redis-prefix') {
      args.redisPrefix = v
      i++
    } else if (k === '--pid') {
      args.pid = Number(v)
      i++
    } else if (k === '--peer-pid') {
      args.peerPid = Number(v)
      i++
    } else if (k === '--internal-token') {
      args.internalToken = v
      i++
    } else if (k === '--out') {
      args.out = v
      i++
    } else if (k === '--steady-rate') {
      args.steadyRate = Number(v)
      i++
    } else if (k === '--steady-sec') {
      args.steadySec = Number(v)
      i++
    } else if (k === '--burst-rate') {
      args.burstRate = Number(v)
      i++
    } else if (k === '--burst-sec') {
      args.burstSec = Number(v)
      i++
    } else if (k === '--dual-subscribers') {
      args.dualSubscribers = Number(v)
      i++
    } else if (k === '--model') {
      args.model = v
      i++
    } else if (k === '--subscribers') {
      args.subscriberCounts = v
        .split(',')
        .map((s) => Number(s.trim()))
        .filter((n) => Number.isFinite(n) && n >= 0)
      i++
    }
  }
  return args
}

function assert(cond, msg) {
  if (!cond) {
    throw new Error(`ASSERTION FAILED: ${msg}`)
  }
}

function sleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms))
}

function percentile(sorted, p) {
  if (!sorted.length) return null
  const idx = Math.min(sorted.length - 1, Math.max(0, Math.ceil((p / 100) * sorted.length) - 1))
  return Number(sorted[idx].toFixed(2))
}

function readProcCpuTicks(pid) {
  if (!pid) return null
  try {
    const stat = fs.readFileSync(`/proc/${pid}/stat`, 'utf8')
    const closeIdx = stat.lastIndexOf(')')
    const fields = stat
      .slice(closeIdx + 2)
      .trim()
      .split(/\s+/)
    const utime = Number(fields[11] || 0)
    const stime = Number(fields[12] || 0)
    return utime + stime
  } catch {
    return null
  }
}

function runPsql(args, sql) {
  const execOpts = { encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] }
  if (args.pgUrl) {
    try {
      return execFileSync('psql', [args.pgUrl, '-v', 'ON_ERROR_STOP=1', '-AtF', '\t', '-c', sql], execOpts)
    } catch {
      // fall through to docker exec
    }
  }
  return execFileSync(
    'docker',
    [
      'exec',
      args.pgContainer,
      'psql',
      '-U',
      args.pgUser,
      '-d',
      args.pgDb,
      '-v',
      'ON_ERROR_STOP=1',
      '-AtF',
      '\t',
      '-c',
      sql,
    ],
    execOpts,
  )
}

function runRedisCli(args, cliArgs) {
  const execOpts = { encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] }
  return execFileSync('docker', ['exec', args.redisContainer, 'redis-cli', ...cliArgs], execOpts).trim()
}

function sqlLiteral(value) {
  return `'${String(value).replace(/'/g, "''")}'`
}

function ensurePgStatStatements(args) {
  runPsql(args, 'CREATE EXTENSION IF NOT EXISTS pg_stat_statements;')
  const check = runPsql(args, 'SELECT COUNT(*) FROM pg_stat_statements;').trim()
  assert(Number.isFinite(Number(check)), `pg_stat_statements must be enabled and queryable, got: ${check}`)
}

function resetPgStatStatements(args) {
  runPsql(args, 'SELECT pg_stat_statements_reset();')
}

function auditPgActivity(args, effectiveAppUser, allowedAppNames, phaseLabel) {
  const raw = runPsql(
    args,
    `SELECT pid, COALESCE(usename, ''), COALESCE(application_name, ''), COALESCE(state, ''),
            LEFT(regexp_replace(COALESCE(query, ''), E'[\\n\\r\\t]+', ' ', 'g'), 140)
     FROM pg_stat_activity
     WHERE datname = current_database()
       AND pid <> pg_backend_pid()
       AND backend_type = 'client backend'
     ORDER BY pid;`,
  ).trim()
  const sessions = []
  const violations = []
  for (const line of raw.split('\n')) {
    if (!line.trim()) continue
    const [pid, usename, appName, state, ...qParts] = line.split('\t')
    sessions.push({ pid: Number(pid), usename, application_name: appName, state, query: qParts.join('\t') })
    if (usename === effectiveAppUser) {
      if (allowedAppNames.length > 0 && !allowedAppNames.includes(appName)) {
        violations.push(
          `[${phaseLabel}] Unexpected application_name="${appName}" for app role "${effectiveAppUser}" (pid=${pid}, allowed=${allowedAppNames.join(',')})`,
        )
      }
    } else if (usename !== args.pgUser) {
      violations.push(
        `[${phaseLabel}] Foreign DB role "${usename}" (app="${appName}", state="${state}", pid=${pid}) connected to db "${args.pgDb}"`,
      )
    }
  }
  return { sessions, violations }
}

function snapshotPgStatStatementsForRole(args, effectiveAppUser) {
  const sql = `
    SELECT
      s.queryid::text,
      s.calls::bigint,
      round(s.total_exec_time::numeric, 3),
      regexp_replace(s.query, E'[\\n\\r\\t]+', ' ', 'g')
    FROM pg_stat_statements s
    JOIN pg_database d ON d.oid = s.dbid
    JOIN pg_roles r ON r.oid = s.userid
    WHERE d.datname = current_database()
      AND r.rolname = ${sqlLiteral(effectiveAppUser)}
      AND s.query NOT ILIKE '%pg_stat_statements%'
      AND s.query NOT LIKE 'SET %'
      AND s.query NOT LIKE 'SHOW %'
    ORDER BY s.calls DESC, s.total_exec_time DESC;
  `
  const raw = runPsql(args, sql).trim()
  const rows = []
  for (const line of raw.split('\n')) {
    if (!line.trim()) continue
    const [queryid, callsStr, execMsStr, ...qParts] = line.split('\t')
    rows.push({
      queryid,
      calls: Number(callsStr || 0),
      totalExecMs: Number(execMsStr || 0),
      query: qParts.join('\t'),
    })
  }
  return rows
}

async function calibrateIdleBackground(args, effectiveAppUser) {
  const idleBgMap = new Map()
  if (!args.idleCalibrateMs || args.idleCalibrateMs <= 0) {
    return { idleBgMap, calibrateMs: 0, queries: [] }
  }
  resetPgStatStatements(args)
  await sleep(args.idleCalibrateMs)
  const rows = snapshotPgStatStatementsForRole(args, effectiveAppUser)
  const elapsedSec = Math.max(args.idleCalibrateMs / 1000, 1)
  for (const r of rows) {
    idleBgMap.set(r.queryid, {
      queryid: r.queryid,
      calls: r.calls,
      ratePerSec: r.calls / elapsedSec,
      query: r.query.slice(0, 260),
    })
  }
  return {
    idleBgMap,
    calibrateMs: args.idleCalibrateMs,
    queries: Array.from(idleBgMap.values()),
  }
}

function summarizeMeasuredPgStats(rows, idleBgMap, elapsedMs, requestCount, effectiveAppUser) {
  const elapsedSec = Math.max(elapsedMs / 1000, 1)
  const measuredRows = []
  const excludedBgRows = []
  let rawRoleTotalSqlCalls = 0
  let measuredTotalSqlCalls = 0
  let excludedBgSqlCalls = 0

  let usageLogsSelects = 0
  let requestAttemptsSelects = 0
  let apiKeysSelects = 0
  let streamReadSelects = 0
  let logWriteInserts = 0

  for (const r of rows) {
    rawRoleTotalSqlCalls += r.calls
    const q = r.query
    const ql = q.toLowerCase()
    const isMeasuredTargetStmt =
      ql.includes('from usage_logs') ||
      ql.includes('from request_attempts') ||
      ql.includes('from api_keys') ||
      ql.includes('from request_log_debug') ||
      ql.includes('into usage_logs') ||
      ql.includes('into request_attempts') ||
      ql.includes('into request_log_debug')
    const bgEntry = idleBgMap.get(r.queryid)
    const maxExpectedBg = bgEntry ? Math.max(4, Math.ceil(bgEntry.ratePerSec * elapsedSec * 3) + 4) : 0
    if (bgEntry && !isMeasuredTargetStmt && r.calls <= maxExpectedBg) {
      excludedBgSqlCalls += r.calls
      excludedBgRows.push({ ...r, query: q.slice(0, 220) })
      continue
    }
    measuredRows.push({ ...r, query: q.slice(0, 220) })
    measuredTotalSqlCalls += r.calls
    if (ql.startsWith('select ') && ql.includes('from usage_logs')) usageLogsSelects += r.calls
    if (ql.startsWith('select ') && ql.includes('from request_attempts')) requestAttemptsSelects += r.calls
    if (ql.startsWith('select ') && ql.includes('from api_keys')) apiKeysSelects += r.calls
    if (
      ql.startsWith('select ') &&
      (ql.includes('from usage_logs') ||
        ql.includes('from request_attempts') ||
        ql.includes('from api_keys') ||
        ql.includes('from users') ||
        ql.includes('from vms') ||
        ql.includes('from accounts') ||
        ql.includes('from request_log_debug'))
    ) {
      streamReadSelects += r.calls
    }
    if (
      ql.startsWith('insert into usage_logs') ||
      ql.startsWith('insert into request_attempts') ||
      ql.startsWith('insert into request_log_debug')
    ) {
      logWriteInserts += r.calls
    }
  }

  return {
    role: effectiveAppUser,
    totalSqlCalls: measuredTotalSqlCalls,
    rawRoleTotalSqlCalls,
    excludedBgSqlCalls,
    usageLogsSelects,
    requestAttemptsSelects,
    apiKeysSelects,
    streamReadSelects,
    logWriteInserts,
    measuredSqlPerRequest: requestCount > 0 ? Number((measuredTotalSqlCalls / requestCount).toFixed(3)) : null,
    streamReadSqlPerRequest: requestCount > 0 ? Number((streamReadSelects / requestCount).toFixed(3)) : null,
    topMeasuredQueries: measuredRows.slice(0, 12),
    excludedBgQueries: excludedBgRows.slice(0, 8),
  }
}

async function fetchDbMetrics(base, apiKey) {
  const res = await fetch(`${base}/api/panel/database/metrics?refresh=1`, {
    headers: { 'x-api-key': apiKey },
  })
  assert(res.ok, `GET ${base}/api/panel/database/metrics failed with ${res.status}`)
  const body = await res.json()
  return body?.data || null
}

async function fetchGatewayStats(base, internalToken) {
  if (!internalToken) return null
  try {
    const res = await fetch(`${base}/internal/v1/gateway/stats`, {
      headers: { 'x-kin-internal-token': internalToken },
    })
    if (!res.ok) return null
    return await res.json()
  } catch {
    return null
  }
}

function parseSseChunk(buffer, chunk, onFrame) {
  const text = (buffer + chunk).replace(/\r\n/g, '\n')
  const parts = text.split('\n\n')
  const rest = parts.pop() ?? ''
  for (const raw of parts) {
    if (!raw.trim()) continue
    if (raw.startsWith(':')) {
      onFrame({ comment: raw.slice(1).trim(), id: null, event: null, data: null })
      continue
    }
    let id = null
    let event = null
    const dataLines = []
    for (const line of raw.split('\n')) {
      if (line.startsWith('id:')) id = line.slice(3).trim()
      else if (line.startsWith('event:')) event = line.slice(6).trim()
      else if (line.startsWith('data:')) dataLines.push(line.slice(5).trimStart())
    }
    onFrame({
      comment: null,
      id,
      event,
      data: dataLines.length ? dataLines.join('\n') : null,
    })
  }
  return rest
}

function parseFrameJson(frame, context) {
  try {
    return JSON.parse(frame.data)
  } catch (err) {
    const snippet = String(frame.data || '').slice(0, 160)
    throw new Error(`[${context}] SSE JSON parse error: ${err?.message || err} (data=${snippet})`)
  }
}

async function openSseSubscriber(base, authHeaders, query, onFrame, extraHeaders = {}) {
  const ac = new AbortController()
  const qs = query ? `?${query}` : ''
  const res = await fetch(`${base}/api/panel/usage-logs/stream${qs}`, {
    headers: {
      Accept: 'text/event-stream',
      ...authHeaders,
      ...extraHeaders,
    },
    signal: ac.signal,
  })
  if (!res.ok) {
    const text = await res.text()
    return {
      status: res.status,
      headers: Object.fromEntries(res.headers.entries()),
      bodyText: text,
      isEnded: () => true,
      getErrors: () => [],
      closedPromise: Promise.resolve(),
      close: async () => {
        ac.abort()
      },
    }
  }
  let resolveConnected
  const connectedPromise = new Promise((resolve) => {
    resolveConnected = resolve
  })
  const reader = res.body.getReader()
  const decoder = new TextDecoder()
  let buffer = ''
  let ended = false
  let closing = false
  const streamErrors = []
  const pump = (async () => {
    try {
      for (;;) {
        let readRes
        try {
          readRes = await reader.read()
        } catch (readErr) {
          if (closing && (readErr?.name === 'AbortError' || ac.signal.aborted)) {
            break
          }
          streamErrors.push(readErr)
          throw readErr
        }
        const { value, done } = readRes
        if (done) break
        const chunk = decoder.decode(value, { stream: true })
        buffer = parseSseChunk(buffer, chunk, (frame) => {
          if (frame.comment === 'connected') resolveConnected(true)
          try {
            onFrame(frame)
          } catch (cbErr) {
            streamErrors.push(cbErr)
            ac.abort()
            throw cbErr
          }
        })
      }
      if (!closing && buffer.trim().length > 0) {
        const trailingErr = new Error(`SSE stream ended with unclosed trailing frame: ${buffer.trim().slice(0, 160)}`)
        streamErrors.push(trailingErr)
        throw trailingErr
      }
    } finally {
      ended = true
      resolveConnected(false)
    }
  })()
  // Prevent unhandled rejection before close() observes streamErrors.
  pump.catch(() => {})
  const connected = await Promise.race([connectedPromise, sleep(5000).then(() => false)])
  if (streamErrors.length > 0) {
    throw streamErrors[0]
  }
  assert(
    connected === true,
    `SSE subscriber to ${base}/api/panel/usage-logs/stream${qs} did not receive ': connected' within 5s`,
  )
  return {
    status: res.status,
    headers: Object.fromEntries(res.headers.entries()),
    isEnded: () => ended,
    getErrors: () => streamErrors.slice(),
    closedPromise: pump,
    close: async () => {
      closing = true
      ac.abort()
      await pump.catch(() => {})
      if (streamErrors.length > 0) {
        throw streamErrors[0]
      }
    },
  }
}

async function sendInference(base, apiKey, model, tag, { stream = false } = {}) {
  const startedAt = Date.now()
  const res = await fetch(`${base}/v1/messages`, {
    method: 'POST',
    headers: {
      'content-type': 'application/json',
      'x-api-key': apiKey,
      'anthropic-version': '2023-06-01',
    },
    body: JSON.stringify({
      model,
      max_tokens: 16,
      stream,
      messages: [{ role: 'user', content: `sse-perf-${tag}` }],
    }),
  })
  const bodyText = await res.text()
  const completedAt = Date.now()
  const reqId = res.headers.get('x-request-id') || res.headers.get('request-id') || null
  return { status: res.status, reqId, startedAt, completedAt, bodyText }
}

async function verifyContractAndResume(args) {
  const auth = { 'x-api-key': args.apiKey }
  const frames = []
  let lastCursor = null
  const sub = await openSseSubscriber(args.base, auth, '', (f) => {
    if (f.id) lastCursor = f.id
    frames.push({ ...f, recvMs: Date.now() })
  })
  assert(sub.status === 200, `Expected 200 from /usage-logs/stream, got ${sub.status}: ${sub.bodyText}`)
  assert(
    (sub.headers['content-type'] || '').includes('text/event-stream'),
    `Bad content-type: ${sub.headers['content-type']}`,
  )
  assert(
    (sub.headers['cache-control'] || '').includes('no-cache'),
    `Bad cache-control: ${sub.headers['cache-control']}`,
  )
  assert(sub.headers['x-accel-buffering'] === 'no', `Bad x-accel-buffering: ${sub.headers['x-accel-buffering']}`)

  const sent = await sendInference(args.base, args.apiKey, args.model, 'parity-1', { stream: true })
  assert(
    sent.status === 200,
    `Contract inference MUST return HTTP 200 (not 400/503), got ${sent.status}: ${sent.bodyText.slice(0, 300)}`,
  )
  assert(Boolean(sent.reqId), 'Inference response missing x-request-id')

  const deadline = Date.now() + 5000
  let completedFrame = null
  let sawInflight = false
  while (Date.now() < deadline && !completedFrame) {
    for (const f of frames) {
      if (f.event !== 'log' || !f.data) continue
      const row = parseFrameJson(f, 'contract-parity')
      if (row.requestId !== sent.reqId) continue
      if (row.inFlight === true) sawInflight = true
      if (row.inFlight === false) {
        completedFrame = { frame: f, row }
        break
      }
    }
    if (!completedFrame) await sleep(20)
  }
  await sub.close()
  assert(Boolean(completedFrame), `Did not receive completed SSE row for reqId=${sent.reqId} within 5s`)
  assert(
    completedFrame.row.statusCode === 200,
    `Expected statusCode=200 in SSE row, got ${completedFrame.row.statusCode}`,
  )

  const targetReqId = completedFrame.row.requestId
  const listRes = await fetch(`${args.base}/api/panel/usage-logs?request_id=${encodeURIComponent(targetReqId)}`, {
    headers: auth,
  })
  assert(listRes.ok, `GET /api/panel/usage-logs returned ${listRes.status}`)
  const listJson = await listRes.json()
  const listRow = listJson?.data?.logs?.[0]
  assert(Boolean(listRow), `GET /api/panel/usage-logs returned no row for ${targetReqId}`)
  const exactParity = JSON.stringify(completedFrame.row) === JSON.stringify(listRow)
  assert(
    exactParity,
    `SSE row != GET /api/panel/usage-logs row!\nSSE:  ${JSON.stringify(completedFrame.row)}\nLIST: ${JSON.stringify(listRow)}`,
  )

  const resumeAnchor = completedFrame.frame.id
  assert(Boolean(resumeAnchor), 'Completed SSE frame missing id cursor')

  // Disconnect & fire 5 real HTTP 200 requests while offline.
  const offlineReqIds = []
  for (let i = 0; i < 5; i++) {
    const r = await sendInference(args.base, args.apiKey, args.model, `resume-${i}`)
    assert(r.status === 200, `Offline resume request ${i} failed with status ${r.status}: ${r.bodyText.slice(0, 200)}`)
    assert(Boolean(r.reqId), `Offline resume request ${i} missing request_id`)
    offlineReqIds.push(r.reqId)
  }
  await sleep(600)

  const replayed = new Set()
  let dupCount = 0
  const seenCompleted = new Set()
  const sub2 = await openSseSubscriber(args.base, auth, `after=${encodeURIComponent(resumeAnchor)}`, (f) => {
    if (f.event !== 'log' || !f.data) return
    const row = parseFrameJson(f, 'contract-resume')
    if (row.inFlight === false) {
      if (seenCompleted.has(row.requestId)) dupCount++
      seenCompleted.add(row.requestId)
      if (offlineReqIds.includes(row.requestId)) replayed.add(row.requestId)
    }
  })
  assert(
    sub2.status === 200,
    `Contract replay with after=${resumeAnchor} MUST return HTTP 200, got ${sub2.status}: ${sub2.bodyText || ''}`,
  )
  const replayDeadline = Date.now() + 4000
  while (Date.now() < replayDeadline && replayed.size < offlineReqIds.length) {
    await sleep(25)
  }
  await sub2.close()
  assert(
    replayed.size === offlineReqIds.length && offlineReqIds.length === 5,
    `Expected 5/5 replayed rows, got ${replayed.size}/${offlineReqIds.length}`,
  )
  assert(dupCount === 0, `Expected 0 replay duplicates, got ${dupCount}`)

  // Strictly verify 409 body has ONLY {"ok":false,"code":"snapshot_required"}.
  const epoch = resumeAnchor.split(':').slice(0, -1).join(':')
  const cases = [
    ['malformed', 'after=not-a-cursor'],
    ['foreign_epoch', 'after=ul-foreign-epoch:1'],
    ['ahead_of_latest', `after=${encodeURIComponent(`${epoch}:9999999`)}`],
  ]
  const conflictResults = {}
  for (const [name, qs] of cases) {
    const r = await fetch(`${args.base}/api/panel/usage-logs/stream?${qs}`, {
      headers: { Accept: 'text/event-stream', ...auth },
    })
    const body = await r.json().catch(() => null)
    assert(r.status === 409, `409 case ${name} returned ${r.status}`)
    assert(
      body && body.ok === false && body.code === 'snapshot_required' && Object.keys(body).length === 2,
      `409 case ${name} body must strictly be {ok:false,code:"snapshot_required"}, got ${JSON.stringify(body)}`,
    )
    conflictResults[name] = { status: r.status, body }
  }

  return {
    headers: {
      contentType: sub.headers['content-type'],
      cacheControl: sub.headers['cache-control'],
      xAccelBuffering: sub.headers['x-accel-buffering'],
    },
    sawInflight,
    exactParity,
    resumeAnchor,
    offlineSent: offlineReqIds.length,
    offlineReplayed: replayed.size,
    replayDuplicates: dupCount,
    conflicts409: conflictResults,
  }
}

async function runSubscriberScenario(
  args,
  { label, writeBase, readBase, subscriberCount, cpuPid, effectiveAppUser, idleBgMap },
) {
  const auth = { 'x-api-key': args.apiKey }
  const completionMap = new Map()
  const perSubRecvMs = Array.from({ length: subscriberCount }, () => new Map())
  const perSubDup = Array.from({ length: subscriberCount }, () => 0)
  let totalDelivered = 0
  let snapshotRequiredSeen = 0

  const subs = []
  for (let i = 0; i < subscriberCount; i++) {
    // 80% unfiltered, 20% model-filtered (matching args.model so every request matches every sub).
    const query = i % 5 === 4 ? `model=${encodeURIComponent(args.model)}` : ''
    const idx = i
    const sub = await openSseSubscriber(readBase, auth, query, (f) => {
      if (f.event === 'snapshot_required') {
        snapshotRequiredSeen++
        return
      }
      if (f.event !== 'log' || !f.data) return
      const now = Date.now()
      const row = parseFrameJson(f, `${label}#${idx}`)
      if (row.inFlight === false && row.requestId) {
        totalDelivered++
        if (perSubRecvMs[idx].has(row.requestId)) {
          perSubDup[idx]++
        } else {
          perSubRecvMs[idx].set(row.requestId, now)
        }
      }
    })
    assert(sub.status === 200, `Subscriber ${i} on ${readBase} failed with status ${sub.status}`)
    subs.push(sub)
  }

  // Drain any quiet time and reset pg_stat_statements right before load starts.
  await sleep(150)
  resetPgStatStatements(args)
  const cpuStart = readProcCpuTicks(cpuPid)
  const metricsStart = await fetchDbMetrics(readBase, args.apiKey)
  const wallStart = Date.now()

  let sampling = true
  const queueDepthSamples = []
  const queueSampler = (async () => {
    while (sampling) {
      const st = await fetchGatewayStats(writeBase, args.internalToken)
      if (st && typeof st.log_queue_depth === 'number') {
        queueDepthSamples.push(st.log_queue_depth)
      }
      await sleep(200)
    }
  })()

  const phases = [
    { name: 'steady', rate: args.steadyRate, sec: args.steadySec },
    { name: 'burst', rate: args.burstRate, sec: args.burstSec },
  ]
  let seq = 0
  let httpErrors = 0
  const firstErrors = []
  const inflightPromises = []

  for (const phase of phases) {
    const ticks = phase.sec * 10
    const perTick = Math.max(1, Math.round(phase.rate / 10))
    const phaseStart = Date.now()
    for (let t = 0; t < ticks; t++) {
      const targetAt = phaseStart + t * 100
      const wait = targetAt - Date.now()
      if (wait > 0) await sleep(wait)
      for (let j = 0; j < perTick; j++) {
        const idTag = `${label}-${phase.name}-${++seq}`
        const p = sendInference(writeBase, args.apiKey, args.model, idTag)
          .then((r) => {
            if (r.status !== 200 || !r.reqId) {
              httpErrors++
              if (firstErrors.length < 5) {
                firstErrors.push({ status: r.status, reqId: r.reqId, body: r.bodyText.slice(0, 160) })
              }
            } else {
              completionMap.set(r.reqId, r.completedAt)
            }
          })
          .catch((err) => {
            httpErrors++
            if (firstErrors.length < 5) firstErrors.push({ err: String(err) })
          })
        inflightPromises.push(p)
      }
    }
  }

  await Promise.all(inflightPromises)

  // Wait up to 3s for every subscriber to drain all committed events (PG flush + 50ms SSE batch + Redis relay).
  const drainDeadline = Date.now() + 3000
  while (Date.now() < drainDeadline) {
    let allCaughtUp = true
    for (let i = 0; i < subscriberCount; i++) {
      let seen = 0
      for (const reqId of completionMap.keys()) {
        if (perSubRecvMs[i].has(reqId)) seen++
      }
      if (seen < completionMap.size) {
        allCaughtUp = false
        break
      }
    }
    if (allCaughtUp) break
    await sleep(40)
  }

  sampling = false
  await queueSampler
  const endGwStats = await fetchGatewayStats(writeBase, args.internalToken)
  const wallElapsedMs = Date.now() - wallStart
  const cpuEnd = readProcCpuTicks(cpuPid)
  const metricsEnd = await fetchDbMetrics(readBase, args.apiKey)
  const rawPgRows = snapshotPgStatStatementsForRole(args, effectiveAppUser)
  const pgStats = summarizeMeasuredPgStats(rawPgRows, idleBgMap, wallElapsedMs, seq, effectiveAppUser)

  for (const sub of subs) {
    await sub.close()
  }

  // Compute per-connection metrics across ALL connections!
  const perConnP50 = []
  const perConnP95 = []
  const perConnP99 = []
  const pooledLatencies = []
  let totalMissed = 0
  let totalDuplicates = 0
  let maxMissedOnAnyConn = 0
  let maxDupOnAnyConn = 0

  for (let i = 0; i < subscriberCount; i++) {
    const lats = []
    let missed = 0
    for (const [reqId, completedAt] of completionMap.entries()) {
      const recvMs = perSubRecvMs[i].get(reqId)
      if (recvMs == null) {
        missed++
      } else {
        const d = Math.max(0, recvMs - completedAt)
        lats.push(d)
        pooledLatencies.push(d)
      }
    }
    lats.sort((a, b) => a - b)
    perConnP50.push(percentile(lats, 50) ?? 0)
    perConnP95.push(percentile(lats, 95) ?? 0)
    perConnP99.push(percentile(lats, 99) ?? 0)
    totalMissed += missed
    totalDuplicates += perSubDup[i]
    if (missed > maxMissedOnAnyConn) maxMissedOnAnyConn = missed
    if (perSubDup[i] > maxDupOnAnyConn) maxDupOnAnyConn = perSubDup[i]
  }
  perConnP50.sort((a, b) => a - b)
  perConnP95.sort((a, b) => a - b)
  perConnP99.sort((a, b) => a - b)
  pooledLatencies.sort((a, b) => a - b)

  const cpuPct =
    cpuStart != null && cpuEnd != null && wallElapsedMs > 0
      ? Number((((cpuEnd - cpuStart) / 100 / (wallElapsedMs / 1000)) * 100).toFixed(2))
      : null

  const streamStart = metricsStart?.usage_logs_stream || {}
  const streamEnd = metricsEnd?.usage_logs_stream || {}
  const pgBatchQueriesDelta = (streamEnd.pg_batch_queries || 0) - (streamStart.pg_batch_queries || 0)
  const missedEventsDelta = (streamEnd.missed_events || 0) - (streamStart.missed_events || 0)
  const droppedSlowDelta = (streamEnd.dropped_slow_consumers || 0) - (streamStart.dropped_slow_consumers || 0)

  const result = {
    label,
    writeBase,
    readBase,
    subscribers: subscriberCount,
    requestsSent: seq,
    httpErrors,
    firstErrors,
    trackedCompleted: completionMap.size,
    totalDeliveredAcrossSubs: totalDelivered,
    totalMissedAcrossSubs: totalMissed,
    maxMissedOnAnyConn,
    totalDuplicatesAcrossSubs: totalDuplicates,
    maxDupOnAnyConn,
    snapshotRequiredSeen,
    perConnectionLatencyMs: {
      p50Min: perConnP50.length ? perConnP50[0] : null,
      p50Median: percentile(perConnP50, 50),
      p50Max: perConnP50.length ? perConnP50[perConnP50.length - 1] : null,
      p95Min: perConnP95.length ? perConnP95[0] : null,
      p95Median: percentile(perConnP95, 50),
      p95Max: perConnP95.length ? perConnP95[perConnP95.length - 1] : null,
      p99Max: perConnP99.length ? perConnP99[perConnP99.length - 1] : null,
    },
    pooledLatencyMs: {
      p50: percentile(pooledLatencies, 50),
      p95: percentile(pooledLatencies, 95),
      p99: percentile(pooledLatencies, 99),
      max: pooledLatencies.length ? pooledLatencies[pooledLatencies.length - 1] : null,
      samples: pooledLatencies.length,
    },
    wallElapsedMs,
    cpuPct,
    pgStatStatements: pgStats,
    pgBatchQueriesDelta,
    missedEventsDelta,
    droppedSlowDelta,
    backlogEnd: streamEnd.backlog_pending_ids ?? null,
    logQueueDepth: {
      samples: queueDepthSamples.length,
      max: queueDepthSamples.length ? Math.max(...queueDepthSamples) : null,
      avg: queueDepthSamples.length
        ? Number((queueDepthSamples.reduce((a, b) => a + b, 0) / queueDepthSamples.length).toFixed(2))
        : null,
      end: endGwStats?.log_queue_depth ?? null,
    },
  }

  // HARD PER-CONNECTION ASSERTIONS — any failure exits non-zero!
  assert(httpErrors === 0, `[${label}] httpErrors=${httpErrors} (must be 0): ${JSON.stringify(firstErrors)}`)
  assert(completionMap.size === seq && seq > 0, `[${label}] trackedCompleted=${completionMap.size} != sent=${seq}`)
  assert(snapshotRequiredSeen === 0, `[${label}] unexpected snapshot_required frames=${snapshotRequiredSeen}`)
  assert(
    totalMissed === 0,
    `[${label}] totalMissedAcrossSubs=${totalMissed} (maxMissedOnAnyConn=${maxMissedOnAnyConn})`,
  )
  assert(
    totalDuplicates === 0,
    `[${label}] totalDuplicatesAcrossSubs=${totalDuplicates} (maxDupOnAnyConn=${maxDupOnAnyConn})`,
  )
  assert(missedEventsDelta === 0, `[${label}] hub missedEventsDelta=${missedEventsDelta}`)
  assert(droppedSlowDelta === 0, `[${label}] hub droppedSlowDelta=${droppedSlowDelta}`)
  assert(
    pgStats.totalSqlCalls > 0 && pgStats.usageLogsSelects > 0,
    `[${label}] pg_stat_statements reported 0 usage_logs SELECTs: ${JSON.stringify(pgStats)}`,
  )

  return result
}

async function verifyFaultTriggersSnapshotRequired(args, targetBase, faultName, injectFault) {
  const auth = { 'x-api-key': args.apiKey }
  let lastCursor = null
  let sawSnapshotRequired = false

  const sub = await openSseSubscriber(targetBase, auth, '', (f) => {
    if (f.id) lastCursor = f.id
    if (f.event === 'snapshot_required') {
      sawSnapshotRequired = true
    } else if (f.event === 'log' && f.data) {
      parseFrameJson(f, `fault-${faultName}`)
    }
  })
  assert(sub.status === 200, `[fault:${faultName}] initial subscribe expected 200, got ${sub.status}`)

  // Fire 1 normal request so we have a valid cursor on targetBase.
  const r0 = await sendInference(args.base, args.apiKey, args.model, `fault-${faultName}-seed`)
  assert(r0.status === 200 && Boolean(r0.reqId), `[fault:${faultName}] seed request failed: ${r0.status}`)
  const seedDeadline = Date.now() + 4000
  while (Date.now() < seedDeadline && !lastCursor) {
    await sleep(25)
  }
  assert(Boolean(lastCursor), `[fault:${faultName}] did not receive initial cursor`)

  const extra = await injectFault()

  // Wait up to 8s (immediate on remote hint gen/seq change, or within 5s periodic watermark reconcile).
  const faultDeadline = Date.now() + 8000
  while (Date.now() < faultDeadline && !sawSnapshotRequired) {
    await sleep(40)
  }
  await sub.close()
  assert(sawSnapshotRequired, `[fault:${faultName}] did not emit event: snapshot_required on ${targetBase}`)

  // Reconnecting with the pre-fault cursor MUST now return HTTP 409 {"ok":false,"code":"snapshot_required"}.
  const r409 = await fetch(`${targetBase}/api/panel/usage-logs/stream?after=${encodeURIComponent(lastCursor)}`, {
    headers: { Accept: 'text/event-stream', ...auth },
  })
  const body409 = await r409.json().catch(() => null)
  assert(r409.status === 409, `[fault:${faultName}] post-fault old cursor expected 409, got ${r409.status}`)
  assert(
    body409 && body409.ok === false && body409.code === 'snapshot_required' && Object.keys(body409).length === 2,
    `[fault:${faultName}] post-fault 409 body invalid: ${JSON.stringify(body409)}`,
  )

  return {
    faultName,
    targetBase,
    sawSnapshotRequired,
    oldCursorStatus: r409.status,
    ...extra,
  }
}

async function runFaultInjectionScenario(args) {
  const targetBase = args.peerBase || args.base
  const seqKey = `${args.redisPrefix}usage_logs:seq`
  const genKey = `${args.redisPrefix}usage_logs:gen`
  const journalKey = `${args.redisPrefix}usage_logs:journal`

  // 1. Unprovable Redis watermark gap (`INCRBY seq 5` without journal).
  const watermarkGap = await verifyFaultTriggersSnapshotRequired(args, targetBase, 'watermark-gap', async () => {
    runRedisCli(args, ['INCRBY', seqKey, '5'])
    const r1 = await sendInference(args.base, args.apiKey, args.model, 'fault-gap-trigger')
    assert(r1.status === 200, `Fault gap trigger request failed: ${r1.status}`)
    return { seqKey }
  })

  // 2. Seq reset (`DEL usage_logs:seq`) + rapid catch-up -> publisher generation increments & triggers snapshot_required.
  const seqReset = await verifyFaultTriggersSnapshotRequired(args, targetBase, 'seq-reset', async () => {
    const genBefore = runRedisCli(args, ['GET', genKey])
    const seqBefore = Number(runRedisCli(args, ['GET', seqKey]) || 0)
    runRedisCli(args, ['DEL', seqKey])
    for (let i = 0; i < 4; i++) {
      const r = await sendInference(args.base, args.apiKey, args.model, `fault-seq-reset-${i}`)
      assert(r.status === 200, `Fault seq-reset trigger ${i} failed: ${r.status}`)
    }
    await sleep(250)
    const genAfter = runRedisCli(args, ['GET', genKey])
    assert(
      Boolean(genAfter) && genAfter !== genBefore,
      `Seq reset MUST rotate ${genKey} (before=${genBefore}, after=${genAfter})`,
    )
    return { seqKey, genKey, seqBefore, genBefore, genAfter }
  })

  // 3. Publisher generation switch / Redis key wipe (`DEL seq gen journal`) -> fresh nonce & snapshot_required.
  const genSwitch = await verifyFaultTriggersSnapshotRequired(args, targetBase, 'gen-switch', async () => {
    const genBefore = runRedisCli(args, ['GET', genKey])
    runRedisCli(args, ['DEL', seqKey, genKey, journalKey])
    const r = await sendInference(args.base, args.apiKey, args.model, 'fault-gen-switch-trigger')
    assert(r.status === 200, `Fault gen-switch trigger failed: ${r.status}`)
    await sleep(250)
    const genAfter = runRedisCli(args, ['GET', genKey])
    assert(
      Boolean(genAfter) && genAfter !== genBefore,
      `Gen switch MUST assign a distinct ${genKey} (before=${genBefore}, after=${genAfter})`,
    )
    return { seqKey, genKey, genBefore, genAfter }
  })

  return {
    targetBase,
    watermarkGap,
    seqReset,
    genSwitch,
  }
}

async function runRevocationScenario(args) {
  const adminAuth = { 'x-api-key': args.apiKey }
  const suffix = `${Date.now()}_${Math.floor(Math.random() * 10000)}`
  const aliceUser = `perf_alice_${suffix}`
  const bobUser = `perf_bob_${suffix}`
  const alicePass = `AlicePass!${suffix}`
  const bobPass = `BobPass!${suffix}`

  // Create 2 tenant users via panel admin API.
  const createUser = async (username, password) => {
    const r = await fetch(`${args.base}/api/panel/users`, {
      method: 'POST',
      headers: { 'content-type': 'application/json', ...adminAuth },
      body: JSON.stringify({ username, password, role: 'user', enabled: true }),
    })
    const j = await r.json().catch(() => null)
    assert(r.status === 200 || r.status === 201, `Create user ${username} failed (${r.status}): ${JSON.stringify(j)}`)
    const id = j?.data?.item?.id || j?.data?.user?.id || j?.data?.id || j?.user?.id
    assert(Boolean(id), `Create user ${username} missing id: ${JSON.stringify(j)}`)
    return id
  }

  const loginUser = async (username, password) => {
    const r = await fetch(`${args.base}/api/panel/login`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ username, password }),
    })
    const j = await r.json().catch(() => null)
    assert(r.status === 200, `Login ${username} failed (${r.status}): ${JSON.stringify(j)}`)
    const token = j?.data?.token || j?.token
    assert(Boolean(token), `Login ${username} missing token: ${JSON.stringify(j)}`)
    return token
  }

  const aliceId = await createUser(aliceUser, alicePass)
  const bobId = await createUser(bobUser, bobPass)
  const aliceToken = await loginUser(aliceUser, alicePass)
  const bobToken = await loginUser(bobUser, bobPass)

  // Create an API key owned by Alice through the real panel API so key hashing, encryption,
  // and gateway auth cache stay identical to production.
  const createKeyRes = await fetch(`${args.base}/api/panel/api-keys`, {
    method: 'POST',
    headers: { 'content-type': 'application/json', authorization: `Bearer ${aliceToken}` },
    body: JSON.stringify({ name: `Perf Rev Key ${suffix}` }),
  })
  const createKeyJson = await createKeyRes.json().catch(() => null)
  assert(
    createKeyRes.status === 200 || createKeyRes.status === 201,
    `Create Alice API key failed (${createKeyRes.status}): ${JSON.stringify(createKeyJson)}`,
  )
  const keyId = createKeyJson?.item?.id || createKeyJson?.data?.item?.id
  const keySecret = createKeyJson?.item?.key || createKeyJson?.data?.item?.key
  assert(Boolean(keyId) && Boolean(keySecret), `Create Alice API key missing id/key: ${JSON.stringify(createKeyJson)}`)
  // Allow this test key to route onto platform mock VMs while remaining tenant-owned by Alice
  // (api_keys.user_id controls panel SSE visibility; api_keys.owner_id controls scheduler pool scope).
  runPsql(args, `UPDATE api_keys SET owner_id = '__platform__' WHERE id = '${keyId}';`)

  let leakedAfterTransferLive = 0
  let leakedAfterTransferReplay = 0
  let leakedAfterLogout = 0

  // 1. Alice subscribes, receives pre-transfer row (via key ownership).
  const aliceFrames = []
  let preTransferCursor = null
  const subAlice = await openSseSubscriber(args.base, { authorization: `Bearer ${aliceToken}` }, '', (f) => {
    if (f.id) preTransferCursor = f.id
    if (f.event === 'log' && f.data) aliceFrames.push(parseFrameJson(f, 'rev-alice'))
  })
  assert(subAlice.status === 200, `Alice subscribe expected 200, got ${subAlice.status}`)

  const preRes = await sendInference(args.base, keySecret, args.model, 'rev-pre-transfer')
  assert(preRes.status === 200 && Boolean(preRes.reqId), `Pre-transfer inference failed: ${preRes.status}`)
  const preDeadline = Date.now() + 4000
  while (Date.now() < preDeadline && !aliceFrames.some((r) => r.requestId === preRes.reqId && r.inFlight === false)) {
    await sleep(25)
  }
  assert(
    aliceFrames.some((r) => r.requestId === preRes.reqId && r.inFlight === false),
    'Alice did not receive pre-transfer row on her own key',
  )
  assert(Boolean(preTransferCursor), 'Missing pre-transfer cursor')

  // Transfer key from Alice -> Bob in PG, then trigger a panel mutation as Bob so gateway cache
  // invalidates and the hub records a key-ownership mutation boundary.
  runPsql(args, `UPDATE api_keys SET user_id = '${bobId}', owner_id = '__platform__' WHERE id = '${keyId}';`)
  const patchRes = await fetch(`${args.base}/api/panel/api-keys/${encodeURIComponent(keyId)}/reset-quota`, {
    method: 'POST',
    headers: { authorization: `Bearer ${bobToken}` },
  })
  assert(
    patchRes.ok,
    `POST /api/panel/api-keys/${keyId}/reset-quota failed (${patchRes.status}): ${await patchRes.text()}`,
  )
  await sleep(100)

  // Open Bob's stream and verify Bob receives post-transfer rows while Alice receives 0!
  const bobFrames = []
  const subBob = await openSseSubscriber(args.base, { authorization: `Bearer ${bobToken}` }, '', (f) => {
    if (f.event === 'log' && f.data) bobFrames.push(parseFrameJson(f, 'rev-bob'))
  })
  assert(subBob.status === 200, `Bob subscribe expected 200, got ${subBob.status}`)
  const preAliceCount = aliceFrames.length

  const postReqIds = []
  for (let i = 0; i < 3; i++) {
    const r = await sendInference(args.base, keySecret, args.model, `rev-post-${i}`)
    assert(r.status === 200 && Boolean(r.reqId), `Post-transfer inference ${i} failed: ${r.status}`)
    postReqIds.push(r.reqId)
  }

  const postDeadline = Date.now() + 4000
  while (
    Date.now() < postDeadline &&
    postReqIds.some((id) => !bobFrames.some((r) => r.requestId === id && r.inFlight === false))
  ) {
    await sleep(30)
  }
  await sleep(250)
  assert(
    postReqIds.every((id) => bobFrames.some((r) => r.requestId === id && r.inFlight === false)),
    `Bob did not receive all 3 post-transfer rows (${postReqIds.join(',')})`,
  )

  for (let i = preAliceCount; i < aliceFrames.length; i++) {
    if (postReqIds.includes(aliceFrames[i].requestId)) {
      leakedAfterTransferLive++
    }
  }
  await subBob.close()

  // Replay check: Alice resumes from `preTransferCursor` -> MUST return HTTP 200 and receive 0 of the post-transfer rows!
  const replayFrames = []
  const subAliceReplay = await openSseSubscriber(
    args.base,
    { authorization: `Bearer ${aliceToken}` },
    `after=${encodeURIComponent(preTransferCursor)}`,
    (f) => {
      if (f.event === 'log' && f.data) {
        const row = parseFrameJson(f, 'rev-alice-replay')
        if (postReqIds.includes(row.requestId) || row.keyId === keyId) {
          replayFrames.push(row)
        }
      }
    },
  )
  assert(
    subAliceReplay.status === 200,
    `Alice replay with after=${preTransferCursor} MUST return HTTP 200, got ${subAliceReplay.status}: ${subAliceReplay.bodyText || ''}`,
  )
  await sleep(300)
  await subAliceReplay.close()
  leakedAfterTransferReplay = replayFrames.length

  // 2. Session logout: Alice logs out -> her open SSE stream MUST close promptly and leak 0 rows!
  const logoutCountBefore = aliceFrames.length
  const logoutAt = Date.now()
  const logoutRes = await fetch(`${args.base}/api/panel/logout`, {
    method: 'POST',
    headers: { authorization: `Bearer ${aliceToken}` },
  })
  assert(logoutRes.ok, `Alice logout failed: ${logoutRes.status}`)

  await Promise.race([subAlice.closedPromise, sleep(3000)])
  const logoutCloseMs = Date.now() - logoutAt
  const closedAfterLogout = subAlice.isEnded()
  await subAlice.close()

  // Fire 2 more requests after logout (on admin key / bob key) and confirm 0 frames after logout.
  for (let i = 0; i < 2; i++) {
    await sendInference(args.base, args.apiKey, args.model, `rev-after-logout-${i}`)
  }
  await sleep(200)
  leakedAfterLogout = Math.max(0, aliceFrames.length - logoutCountBefore)

  const totalLeaked = leakedAfterTransferLive + leakedAfterTransferReplay + leakedAfterLogout

  // Cleanup test key & users cleanly.
  runPsql(
    args,
    `DELETE FROM api_keys WHERE id = '${keyId}';
     DELETE FROM panel_sessions WHERE username IN ('${aliceUser}', '${bobUser}');
     DELETE FROM users WHERE id IN ('${aliceId}', '${bobId}');`,
  )

  assert(closedAfterLogout, `Alice SSE stream did not close after logout within 3s (elapsed=${logoutCloseMs}ms)`)
  assert(
    totalLeaked === 0,
    `Revocation leak detected! live=${leakedAfterTransferLive}, replay=${leakedAfterTransferReplay}, afterLogout=${leakedAfterLogout}`,
  )

  return {
    closedAfterLogout,
    logoutCloseMs,
    leakedAfterTransferLive,
    leakedAfterTransferReplay,
    leakedAfterLogout,
    totalLeakedRows: totalLeaked,
  }
}

async function main() {
  const args = parseArgs(process.argv)
  assert(Boolean(args.apiKey), 'Missing --api-key or KIN_API_KEY')

  const effectiveAppUser = args.pgAppUser || args.pgUser
  const allowedAppNames = String(args.pgAppName || '')
    .split(',')
    .map((s) => s.trim())
    .filter(Boolean)

  console.log(
    `[stream-perf] base=${args.base} peer=${args.peerBase || 'none'} pgRole=${effectiveAppUser} idleCalibrateMs=${args.idleCalibrateMs} steady=${args.steadyRate}/s*${args.steadySec}s burst=${args.burstRate}/s*${args.burstSec}s subs=${args.subscriberCounts.join(',')}`,
  )

  ensurePgStatStatements(args)
  const pgActivityBefore = auditPgActivity(args, effectiveAppUser, allowedAppNames, 'pre-run')
  if (pgActivityBefore.violations.length > 0) {
    console.warn('[stream-perf] pg_stat_activity warnings:', pgActivityBefore.violations)
  }

  const idleCalibration = await calibrateIdleBackground(args, effectiveAppUser)
  console.log(
    `[stream-perf] idle calibration (${idleCalibration.calibrateMs}ms, role=${effectiveAppUser}): ${idleCalibration.queries.length} background queryids`,
  )

  const contract = await verifyContractAndResume(args)
  console.log('[stream-perf] contract & resume PASS:', JSON.stringify(contract))

  const scenarios = []
  for (const n of args.subscriberCounts) {
    console.log(`[stream-perf] running single-instance subscribers=${n}...`)
    const res = await runSubscriberScenario(args, {
      label: `single-sub-${n}`,
      writeBase: args.base,
      readBase: args.base,
      subscriberCount: n,
      cpuPid: args.pid,
      effectiveAppUser,
      idleBgMap: idleCalibration.idleBgMap,
    })
    console.log(`[stream-perf] single-sub-${n} PASS:`, JSON.stringify(res))
    scenarios.push(res)
    await sleep(400)
  }

  let dualInstance = null
  if (args.peerBase) {
    console.log(
      `[stream-perf] running dual-instance write=${args.base} -> read=${args.peerBase} subscribers=${args.dualSubscribers}...`,
    )
    dualInstance = await runSubscriberScenario(args, {
      label: `dual-sub-${args.dualSubscribers}`,
      writeBase: args.base,
      readBase: args.peerBase,
      subscriberCount: args.dualSubscribers,
      cpuPid: args.peerPid || args.pid,
      effectiveAppUser,
      idleBgMap: idleCalibration.idleBgMap,
    })
    console.log('[stream-perf] dual-instance PASS:', JSON.stringify(dualInstance))
    await sleep(400)
  }

  const faultInjection = await runFaultInjectionScenario(args)
  console.log('[stream-perf] fault-injection PASS:', JSON.stringify(faultInjection))

  const revocation = await runRevocationScenario(args)
  console.log('[stream-perf] revocation PASS:', JSON.stringify(revocation))

  const report = {
    generatedAt: new Date().toISOString(),
    config: {
      base: args.base,
      peerBase: args.peerBase || null,
      pgRole: effectiveAppUser,
      idleCalibrateMs: args.idleCalibrateMs,
      steadyRate: args.steadyRate,
      steadySec: args.steadySec,
      burstRate: args.burstRate,
      burstSec: args.burstSec,
      subscriberCounts: args.subscriberCounts,
      dualSubscribers: args.peerBase ? args.dualSubscribers : null,
    },
    idleCalibration: {
      calibrateMs: idleCalibration.calibrateMs,
      backgroundQueries: idleCalibration.queries,
    },
    pgActivityBefore,
    contract,
    scenarios,
    dualInstance,
    faultInjection,
    revocation,
  }

  fs.mkdirSync(path.dirname(args.out), { recursive: true })
  fs.writeFileSync(args.out, JSON.stringify(report, null, 2) + '\n')
  console.log(`[stream-perf] ALL ASSERTIONS PASSED; wrote report to ${args.out}`)
}

main().catch((err) => {
  console.error('[stream-perf] FAILED:', err)
  process.exit(1)
})
