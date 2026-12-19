#!/usr/bin/env node
/**
 * Live WSL verification & load benchmark for `GET /api/panel/usage-logs/stream` SSE.
 *
 * Verifies:
 *   1. SSE headers, `: connected` preamble, in-flight -> completed upsert, and field-for-field
 *      parity between SSE `event: log` and `GET /api/panel/usage-logs`.
 *   2. Disconnect + `?after=` resume (0 lost / 0 dup) and HTTP 409 `snapshot_required` cases
 *      (malformed cursor, foreign epoch, ahead-of-latest seq).
 *   3. Completion-to-SSE latency (p50 / p95 / p99), process CPU %, PG query counts, and log-sink
 *      queue backlog under 1 / 20 / 100 concurrent subscribers at 100 req/s sustained + 500 req/s
 *      short burst.
 *
 * Usage (on WSL):
 *   node scripts/perf/pg-redis-inheritance/stream.mjs \
 *     --base http://127.0.0.1:13800 \
 *     --api-key "$KIN_API_KEY" \
 *     --pg-url "$DATABASE_URL" \
 *     --pid <kin-gateway-pid> \
 *     --out /tmp/vm2api-pg-redis-perf/stream-summary.json
 */

import fs from 'node:fs'
import path from 'node:path'
import { execFileSync } from 'node:child_process'

function parseArgs(argv) {
  const args = {
    base: process.env.VM2API_BASE_URL || 'http://127.0.0.1:13800',
    apiKey: process.env.KIN_API_KEY || '',
    pgUrl: process.env.DATABASE_URL || '',
    pgSchema: process.env.VM2API_PG_SCHEMA || '',
    pid: process.env.VM2API_PID ? Number(process.env.VM2API_PID) : null,
    internalToken: process.env.KIN_INTERNAL_TOKEN || '',
    out: process.env.PERF_OUT || '/tmp/vm2api-pg-redis-perf/stream-summary.json',
    steadyRate: 100,
    steadySec: 8,
    burstRate: 500,
    burstSec: 2,
    subscriberCounts: [0, 1, 20, 100],
  }
  for (let i = 2; i < argv.length; i++) {
    const k = argv[i]
    const v = argv[i + 1]
    if (k === '--base') { args.base = v; i++ }
    else if (k === '--api-key') { args.apiKey = v; i++ }
    else if (k === '--pg-url') { args.pgUrl = v; i++ }
    else if (k === '--pg-schema') { args.pgSchema = v; i++ }
    else if (k === '--pid') { args.pid = Number(v); i++ }
    else if (k === '--internal-token') { args.internalToken = v; i++ }
    else if (k === '--out') { args.out = v; i++ }
    else if (k === '--steady-rate') { args.steadyRate = Number(v); i++ }
    else if (k === '--steady-sec') { args.steadySec = Number(v); i++ }
    else if (k === '--burst-rate') { args.burstRate = Number(v); i++ }
    else if (k === '--burst-sec') { args.burstSec = Number(v); i++ }
    else if (k === '--subscribers') {
      args.subscriberCounts = v.split(',').map((s) => Number(s.trim())).filter((n) => Number.isFinite(n) && n >= 0)
      i++
    }
  }
  return args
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
    const fields = stat.slice(closeIdx + 2).trim().split(/\s+/)
    // utime is field 14 overall => index 11 after comm; stime is index 12.
    const utime = Number(fields[11] || 0)
    const stime = Number(fields[12] || 0)
    return utime + stime
  } catch {
    return null
  }
}

function queryPgTableScans(pgUrl, pgSchema) {
  const schemaClause = pgSchema ? ` AND schemaname = '${pgSchema.replace(/[^a-zA-Z0-9_]/g, '')}'` : ''
  const sql = `SELECT relname, COALESCE(seq_scan, 0) + COALESCE(idx_scan, 0) AS scans
    FROM pg_stat_user_tables
    WHERE relname IN ('usage_logs', 'request_attempts', 'api_keys')${schemaClause}
    ORDER BY relname;`
  const run = (cmd, argv) =>
    execFileSync(cmd, argv, { encoding: 'utf8', stdio: ['ignore', 'pipe', 'ignore'] })
  let out = null
  try {
    out = run('psql', [pgUrl, '-AtF', ',', '-c', sql])
  } catch {
    try {
      out = run('docker', [
        'exec',
        'vm2api-wsl-stack-postgres-test-1',
        'psql',
        '-U',
        'vm2api',
        '-d',
        'vm2api',
        '-AtF',
        ',',
        '-c',
        sql,
      ])
    } catch {
      return null
    }
  }
  const map = {}
  for (const line of out.trim().split('\n')) {
    if (!line) continue
    const [rel, scans] = line.split(',')
    map[rel] = Number(scans || 0)
  }
  return map
}

async function fetchDbMetrics(base, apiKey) {
  const res = await fetch(`${base}/api/panel/database/metrics?refresh=1`, {
    headers: { 'x-api-key': apiKey },
  })
  if (!res.ok) return null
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

async function openSseSubscriber(base, apiKey, query, onFrame, extraHeaders = {}) {
  const ac = new AbortController()
  const qs = query ? `?${query}` : ''
  const res = await fetch(`${base}/api/panel/usage-logs/stream${qs}`, {
    headers: {
      Accept: 'text/event-stream',
      'x-api-key': apiKey,
      ...extraHeaders,
    },
    signal: ac.signal,
  })
  if (!res.ok) {
    const text = await res.text()
    return { status: res.status, headers: Object.fromEntries(res.headers.entries()), bodyText: text, close: () => ac.abort() }
  }
  let resolveConnected
  const connectedPromise = new Promise((resolve) => { resolveConnected = resolve })
  const reader = res.body.getReader()
  const decoder = new TextDecoder()
  let buffer = ''
  const pump = (async () => {
    try {
      for (;;) {
        const { value, done } = await reader.read()
        if (done) break
        const chunk = decoder.decode(value, { stream: true })
        buffer = parseSseChunk(buffer, chunk, (frame) => {
          if (frame.comment === 'connected') resolveConnected(true)
          onFrame(frame)
        })
      }
    } catch {
      // expected on abort
    } finally {
      resolveConnected(false)
    }
  })()
  await Promise.race([connectedPromise, sleep(5000)])
  return {
    status: res.status,
    headers: Object.fromEntries(res.headers.entries()),
    close: () => {
      ac.abort()
      return pump.catch(() => {})
    },
  }
}

async function sendSyntheticInference(base, apiKey, tag) {
  const startedAt = Date.now()
  const res = await fetch(`${base}/v1/messages`, {
    method: 'POST',
    headers: {
      'content-type': 'application/json',
      'x-api-key': apiKey,
      'anthropic-version': '2023-06-01',
    },
    body: JSON.stringify({
      model: 'claude-sonnet-4-6',
      max_tokens: 16,
      messages: [{ role: 'user', content: `sse-perf-${tag}` }],
    }),
  })
  await res.text()
  const completedAt = Date.now()
  const reqId = res.headers.get('x-request-id') || res.headers.get('request-id') || null
  return { status: res.status, reqId, startedAt, completedAt }
}

async function verifyContractAndResume(args) {
  const frames = []
  let lastCursor = null
  const sub = await openSseSubscriber(args.base, args.apiKey, '', (f) => {
    if (f.id) lastCursor = f.id
    frames.push({ ...f, recvMs: Date.now() })
  })
  if (sub.status !== 200) {
    throw new Error(`Expected 200 from /usage-logs/stream, got ${sub.status}: ${sub.bodyText}`)
  }

  // Fire one request and verify SSE completed row matches GET /api/panel/usage-logs field-for-field.
  const sent = await sendSyntheticInference(args.base, args.apiKey, 'parity-1')
  const deadline = Date.now() + 5000
  let completedFrame = null
  let sawInflight = false
  while (Date.now() < deadline && !completedFrame) {
    for (const f of frames) {
      if (f.event !== 'log' || !f.data) continue
      const row = JSON.parse(f.data)
      if (sent.reqId && row.requestId !== sent.reqId) continue
      if (row.inFlight === true) sawInflight = true
      if (row.inFlight === false) {
        completedFrame = { frame: f, row }
        break
      }
    }
    if (!completedFrame) await sleep(25)
  }
  if (!completedFrame) {
    await sub.close()
    throw new Error(`Did not receive completed SSE row for reqId=${sent.reqId} within 5s`)
  }
  const targetReqId = completedFrame.row.requestId
  const listRes = await fetch(
    `${args.base}/api/panel/usage-logs?request_id=${encodeURIComponent(targetReqId)}`,
    { headers: { 'x-api-key': args.apiKey } },
  )
  const listJson = await listRes.json()
  const listRow = listJson?.data?.logs?.[0]
  const exactParity = JSON.stringify(completedFrame.row) === JSON.stringify(listRow)

  const resumeAnchor = completedFrame.frame.id
  await sub.close()

  // Disconnect & fire 5 requests while offline.
  const offlineReqIds = []
  for (let i = 0; i < 5; i++) {
    const r = await sendSyntheticInference(args.base, args.apiKey, `resume-${i}`)
    if (r.reqId) offlineReqIds.push(r.reqId)
  }
  await sleep(600)

  // Reconnect with `?after=<resumeAnchor>` and confirm all 5 missed completed rows replay.
  const replayed = new Set()
  let dupCount = 0
  const seenCompleted = new Set()
  const sub2 = await openSseSubscriber(
    args.base,
    args.apiKey,
    `after=${encodeURIComponent(resumeAnchor)}`,
    (f) => {
      if (f.event !== 'log' || !f.data) return
      const row = JSON.parse(f.data)
      if (row.inFlight === false) {
        if (seenCompleted.has(row.requestId)) dupCount++
        seenCompleted.add(row.requestId)
        if (offlineReqIds.includes(row.requestId)) replayed.add(row.requestId)
      }
    },
  )
  const replayDeadline = Date.now() + 3000
  while (Date.now() < replayDeadline && replayed.size < offlineReqIds.length) {
    await sleep(30)
  }
  await sub2.close()

  // Verify 409 cases (malformed, foreign epoch, ahead of latest).
  const epoch = resumeAnchor.split(':').slice(0, -1).join(':')
  const cases = [
    ['malformed', 'after=not-a-cursor'],
    ['foreign_epoch', 'after=ul-foreign-epoch:1'],
    ['ahead_of_latest', `after=${encodeURIComponent(`${epoch}:9999999`)}`],
  ]
  const conflictResults = {}
  for (const [name, qs] of cases) {
    const r = await fetch(`${args.base}/api/panel/usage-logs/stream?${qs}`, {
      headers: { Accept: 'text/event-stream', 'x-api-key': args.apiKey },
    })
    const body = await r.json().catch(() => null)
    conflictResults[name] = {
      status: r.status,
      ok: body?.ok ?? null,
      code: body?.code ?? null,
    }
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

async function runSubscriberScenario(args, subscriberCount) {
  const completionMap = new Map()
  const firstSseMap = new Map()
  let totalDelivered = 0
  let totalDupCompleted = 0
  const perSubSeen = Array.from({ length: subscriberCount }, () => new Set())

  const subs = []
  for (let i = 0; i < subscriberCount; i++) {
    // Mix unfiltered and filtered subscribers (80% unfiltered, 20% model-filtered)
    const query = i % 5 === 4 ? 'model=claude-sonnet-4-6' : ''
    const idx = i
    const sub = await openSseSubscriber(args.base, args.apiKey, query, (f) => {
      if (f.event !== 'log' || !f.data) return
      const now = Date.now()
      const row = JSON.parse(f.data)
      if (row.inFlight === false && row.requestId) {
        totalDelivered++
        if (perSubSeen[idx].has(row.requestId)) {
          totalDupCompleted++
        } else {
          perSubSeen[idx].add(row.requestId)
        }
        if (idx === 0 && !firstSseMap.has(row.requestId)) {
          firstSseMap.set(row.requestId, now)
        }
      }
    })
    if (sub.status !== 200) {
      throw new Error(`Subscriber ${i} failed with status ${sub.status}`)
    }
    subs.push(sub)
  }

  const cpuStart = readProcCpuTicks(args.pid)
  const pgScansStart = queryPgTableScans(args.pgUrl, args.pgSchema)
  const metricsStart = await fetchDbMetrics(args.base, args.apiKey)
  const wallStart = Date.now()

  // Sample gateway log_queue_depth every 200ms during load to check write-queue stability.
  let sampling = true
  const queueDepthSamples = []
  const queueSampler = (async () => {
    while (sampling) {
      const st = await fetchGatewayStats(args.base, args.internalToken)
      if (st && typeof st.log_queue_depth === 'number') {
        queueDepthSamples.push(st.log_queue_depth)
      }
      await sleep(200)
    }
  })()

  // Phase 1: steadyRate req/s for steadySec seconds.
  // Phase 2: burstRate req/s for burstSec seconds.
  const phases = [
    { name: 'steady', rate: args.steadyRate, sec: args.steadySec },
    { name: 'burst', rate: args.burstRate, sec: args.burstSec },
  ]
  let seq = 0
  let httpErrors = 0
  const inflightPromises = []

  for (const phase of phases) {
    const ticks = phase.sec * 10 // 100ms pacing buckets
    const perTick = Math.max(1, Math.round(phase.rate / 10))
    const phaseStart = Date.now()
    for (let t = 0; t < ticks; t++) {
      const targetAt = phaseStart + t * 100
      const wait = targetAt - Date.now()
      if (wait > 0) await sleep(wait)
      for (let j = 0; j < perTick; j++) {
        const idTag = `${subscriberCount}-${phase.name}-${++seq}`
        const p = sendSyntheticInference(args.base, args.apiKey, idTag)
          .then((r) => {
            if (r.status >= 400) httpErrors++
            if (r.reqId) completionMap.set(r.reqId, r.completedAt)
          })
          .catch(() => { httpErrors++ })
        inflightPromises.push(p)
      }
    }
  }

  await Promise.all(inflightPromises)
  // Allow final PG flush (200ms) + SSE 50ms batch to drain.
  await sleep(750)
  sampling = false
  await queueSampler
  const endGwStats = await fetchGatewayStats(args.base, args.internalToken)

  const wallElapsedMs = Date.now() - wallStart
  const cpuEnd = readProcCpuTicks(args.pid)
  const pgScansEnd = queryPgTableScans(args.pgUrl, args.pgSchema)
  const metricsEnd = await fetchDbMetrics(args.base, args.apiKey)

  for (const sub of subs) {
    await sub.close()
  }

  const latencies = []
  let matched = 0
  for (const [reqId, completedAt] of completionMap.entries()) {
    const sseAt = firstSseMap.get(reqId)
    if (sseAt != null) {
      matched++
      latencies.push(Math.max(0, sseAt - completedAt))
    }
  }
  latencies.sort((a, b) => a - b)

  // Linux USER_HZ is 100 ticks/sec.
  const cpuPct =
    cpuStart != null && cpuEnd != null && wallElapsedMs > 0
      ? Number((((cpuEnd - cpuStart) / 100 / (wallElapsedMs / 1000)) * 100).toFixed(2))
      : null

  const pgScansDelta =
    pgScansStart && pgScansEnd
      ? Object.fromEntries(
          Object.keys(pgScansEnd).map((k) => [k, (pgScansEnd[k] || 0) - (pgScansStart[k] || 0)]),
        )
      : null

  const streamStart = metricsStart?.usage_logs_stream || {}
  const streamEnd = metricsEnd?.usage_logs_stream || {}

  return {
    subscribers: subscriberCount,
    requestsSent: seq,
    httpErrors,
    trackedCompleted: completionMap.size,
    sub0Matched: matched,
    totalDeliveredAcrossSubs: totalDelivered,
    duplicateCompletedFrames: totalDupCompleted,
    completionToSseMs: {
      p50: percentile(latencies, 50),
      p95: percentile(latencies, 95),
      p99: percentile(latencies, 99),
      max: latencies.length ? latencies[latencies.length - 1] : null,
      samples: latencies.length,
    },
    wallElapsedMs,
    cpuPct,
    pgBatchQueriesDelta: (streamEnd.pg_batch_queries || 0) - (streamStart.pg_batch_queries || 0),
    pgBatchRowsDelta: (streamEnd.pg_batch_rows || 0) - (streamStart.pg_batch_rows || 0),
    missedEventsDelta: (streamEnd.missed_events || 0) - (streamStart.missed_events || 0),
    droppedSlowDelta: (streamEnd.dropped_slow_consumers || 0) - (streamStart.dropped_slow_consumers || 0),
    backlogEnd: streamEnd.backlog_pending_ids ?? null,
    logQueueDepth: {
      samples: queueDepthSamples.length,
      max: queueDepthSamples.length ? Math.max(...queueDepthSamples) : null,
      avg: queueDepthSamples.length
        ? Number((queueDepthSamples.reduce((a, b) => a + b, 0) / queueDepthSamples.length).toFixed(2))
        : null,
      end: endGwStats?.log_queue_depth ?? null,
    },
    pgTableScansDelta: pgScansDelta,
  }
}

async function main() {
  const args = parseArgs(process.argv)
  if (!args.apiKey) {
    throw new Error('Missing --api-key or KIN_API_KEY')
  }
  console.log(`[stream-perf] target=${args.base} steady=${args.steadyRate}/s*${args.steadySec}s burst=${args.burstRate}/s*${args.burstSec}s subs=${args.subscriberCounts.join(',')}`)

  const contract = await verifyContractAndResume(args)
  console.log('[stream-perf] contract & resume:', JSON.stringify(contract))

  const scenarios = []
  for (const n of args.subscriberCounts) {
    console.log(`[stream-perf] running subscribers=${n}...`)
    const res = await runSubscriberScenario(args, n)
    console.log(`[stream-perf] subscribers=${n}:`, JSON.stringify(res))
    scenarios.push(res)
    await sleep(500)
  }

  const report = {
    generatedAt: new Date().toISOString(),
    config: {
      base: args.base,
      steadyRate: args.steadyRate,
      steadySec: args.steadySec,
      burstRate: args.burstRate,
      burstSec: args.burstSec,
      subscriberCounts: args.subscriberCounts,
    },
    contract,
    scenarios,
  }

  fs.mkdirSync(path.dirname(args.out), { recursive: true })
  fs.writeFileSync(args.out, JSON.stringify(report, null, 2) + '\n')
  console.log(`[stream-perf] wrote report to ${args.out}`)
}

main().catch((err) => {
  console.error('[stream-perf] FAILED:', err)
  process.exit(1)
})
