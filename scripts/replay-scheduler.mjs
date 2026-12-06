#!/usr/bin/env node
/**
 * Offline, zero-production deterministic local replay CLI for Rust `kin-scheduler`
 * and Node control-plane parity verification:
 *   - Stage 0: Prod-path & non-loopback host safety guard (fail-closed)
 *   - Stage 1: 3 Main Pools (Anthropic / OpenAI / Google) x 2 States (available [restricted sunk] vs unavailable)
 *              + Native business gates + Automatic recovery
 *   - Stage 2: Strict Priority Tiers + Same-Priority Weight + Web Strategies (`balanced` / `fill` / `cache_first`)
 *   - Stage 3: 12,000 Preloaded Sticky Bindings + Saturated 200-Way Burst Atomic Pre-Admission Queue
 *   - Stage 4: Node Control-Plane <-> Rust IPC + Golden `/internal/v1/live` & Two-State API Projection Parity
 *
 * Strictly isolated: spawns real `bin/kin-scheduler` in a temporary directory over
 * loopback UDS/TCP and refuses any path targeting live repo state (`vms/`, `data/`, `.local/`),
 * system install dirs (`/opt/`, `/etc/`, `/var/lib/`), personal credentials (`~/.claude`, `~/.codex`),
 * or any non-loopback host.
 *
 * Usage:
 *   node scripts/replay-scheduler.mjs
 *   node scripts/replay-scheduler.mjs --stage 1,2,3,4
 *   node scripts/replay-scheduler.mjs --bin bin/kin-scheduler --out-golden /tmp/golden.json
 *   node scripts/replay-scheduler.mjs --check-guard
 *   node scripts/replay-scheduler.mjs --json
 */
import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import crypto from 'node:crypto'
import fs from 'node:fs'
import http from 'node:http'
import os from 'node:os'
import path from 'node:path'
import { performance } from 'node:perf_hooks'
import { fileURLToPath } from 'node:url'

const __dirname = path.dirname(fileURLToPath(import.meta.url))
const REPO_ROOT = path.resolve(__dirname, '..')
const TOKEN_HEADER = 'x-kin-internal-token'

const LOOPBACK_HOSTS = new Set(['127.0.0.1', 'localhost', '::1'])

const FORBIDDEN_SYSTEM_PREFIXES = ['/opt/', '/etc/', '/var/lib/', '/srv/', '/root/']
const FORBIDDEN_CREDENTIAL_SEGMENTS = ['/.claude', '/.codex', '/.ssh', '/.aws']
const LIVE_REPO_SUBDIRS = ['vms', 'data', '.local']

const VALID_MAIN_POOLS = new Set(['anthropic', 'openai', 'google'])
const VALID_AVAILABILITY_STATES = new Set(['available', 'unavailable'])
const VALID_RESTRICT_REASONS = new Set([
  'seats_full',
  'rate_limited_429',
  'quota_gate_reached',
  'new_sessions_blocked',
  'active_hours_rest',
])
const VALID_UNAVAILABLE_REASONS = new Set([
  'disabled',
  'permanent_ban',
  'auth_dead',
  'offline',
  'proxy_not_ready',
  'license_invalid',
  'hard_fault_cooldown',
])

function normalizeForMatch(p) {
  return String(p || '')
    .trim()
    .replace(/\\/g, '/')
    .toLowerCase()
}

function isSameOrInside(normTarget, normBlocked) {
  if (!normBlocked) return false
  const cleanBlocked = normBlocked.replace(/\/+$/, '')
  return normTarget === cleanBlocked || normTarget.startsWith(`${cleanBlocked}/`)
}

/**
 * Safety rail: refuses live repo state (`vms/`, `data/`, `.local/`), system install/state
 * directories (`/opt/`, `/etc/`, `/var/lib/`, `/srv/`, `/root/`), configured live data dirs,
 * and personal OAuth/credential directories (`~/.claude`, `~/.codex`, `~/.ssh`, `~/.aws`).
 */
export function assertSafeReplayPath(targetPath, { repoRoot = REPO_ROOT, label = 'path', env = process.env } = {}) {
  const raw = String(targetPath || '').trim()
  if (!raw) throw new Error(`Invalid replay ${label}: empty path`)

  const normRaw = normalizeForMatch(raw)
  for (const prefix of FORBIDDEN_SYSTEM_PREFIXES) {
    if (normRaw.startsWith(prefix) || normRaw === prefix.slice(0, -1)) {
      throw new Error(`Refusing unsafe replay ${label} targeting system directory (${prefix}): ${raw}`)
    }
  }
  for (const seg of FORBIDDEN_CREDENTIAL_SEGMENTS) {
    if (normRaw.includes(`${seg}/`) || normRaw.endsWith(seg)) {
      throw new Error(`Refusing unsafe replay ${label} targeting credential segment (${seg}): ${raw}`)
    }
  }

  const resolved = path.resolve(raw)
  const normResolved = normalizeForMatch(resolved)

  for (const prefix of FORBIDDEN_SYSTEM_PREFIXES) {
    if (normResolved.startsWith(prefix) || normResolved === prefix.slice(0, -1)) {
      throw new Error(`Refusing unsafe replay ${label} resolving to system directory (${prefix}): ${resolved}`)
    }
  }

  const homeDir = normalizeForMatch(os.homedir())
  if (homeDir) {
    for (const seg of FORBIDDEN_CREDENTIAL_SEGMENTS) {
      if (isSameOrInside(normResolved, `${homeDir}${seg}`)) {
        throw new Error(`Refusing unsafe replay ${label} targeting credential directory: ${resolved}`)
      }
    }
  }

  const resolvedRepo = path.resolve(repoRoot)
  for (const sub of LIVE_REPO_SUBDIRS) {
    const blocked = normalizeForMatch(path.join(resolvedRepo, sub))
    if (isSameOrInside(normResolved, blocked)) {
      throw new Error(`Refusing unsafe replay ${label} targeting repo live state (${sub}): ${resolved}`)
    }
  }

  for (const envKey of ['VM2API_DATA_DIR', 'KIN_DATA_DIR', 'VM2API_VMS_DIR']) {
    const envVal = String(env?.[envKey] || '').trim()
    if (!envVal) continue
    const blocked = normalizeForMatch(path.resolve(envVal))
    if (isSameOrInside(normResolved, blocked)) {
      throw new Error(`Refusing unsafe replay ${label} targeting ${envKey}: ${resolved}`)
    }
  }

  return resolved
}

/**
 * Safety rail: strict loopback-only allowlist (refuses any remote IPv4/IPv6/hostname).
 */
export function assertSafeReplayHost(host) {
  const clean = String(host || '')
    .trim()
    .replace(/^\[|\]$/g, '')
    .toLowerCase()
  if (!LOOPBACK_HOSTS.has(clean)) {
    throw new Error(`Refusing unsafe replay target host (loopback only): ${clean || '<empty>'}`)
  }
  return clean
}

export function resolveSchedulerBin(explicitBin = '') {
  const binName = process.platform === 'win32' ? 'kin-scheduler.exe' : 'kin-scheduler'
  const candidates = [
    explicitBin,
    process.env.KIN_SCHEDULER_BIN,
    path.join(REPO_ROOT, 'bin', binName),
    path.join(REPO_ROOT, 'scheduler', 'target', 'release', binName),
    path.join(REPO_ROOT, 'scheduler', 'target', 'debug', binName),
  ].filter(Boolean)
  for (const c of candidates) {
    if (fs.existsSync(c)) return path.resolve(c)
  }
  throw new Error(`kin-scheduler binary not found. Tried:\n  ${candidates.join('\n  ')}`)
}

export function computeStats(samples) {
  const n = samples.length
  if (!n) return { count: 0, min: 0, p50: 0, p95: 0, p99: 0, max: 0, mean: 0 }
  const sorted = Float64Array.from(samples).sort()
  let sum = 0
  for (let i = 0; i < n; i += 1) sum += sorted[i]
  const pct = (p) => {
    const idx = Math.min(n - 1, Math.max(0, Math.ceil((p / 100) * n) - 1))
    return Math.round(sorted[idx] * 100) / 100
  }
  return {
    count: n,
    min: Math.round(sorted[0] * 100) / 100,
    p50: pct(50),
    p95: pct(95),
    p99: pct(99),
    max: Math.round(sorted[n - 1] * 100) / 100,
    mean: Math.round((sum / n) * 100) / 100,
  }
}

function sleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms))
}

function parseArgs(argv) {
  const opts = {
    bin: '',
    stages: new Set(['0', '1', '2', '3', '4']),
    workDir: '',
    outGolden: '',
    json: false,
    keepTmp: false,
    checkGuard: false,
    maxDecideP99Us: 2_000,
  }
  for (let i = 0; i < argv.length; i += 1) {
    const a = argv[i]
    if (a === '--bin') opts.bin = String(argv[++i] || '')
    else if (a === '--stage') {
      const raw = String(argv[++i] || 'all')
        .trim()
        .toLowerCase()
      if (raw !== 'all') {
        opts.stages = new Set(
          raw
            .split(',')
            .map((s) => s.trim())
            .filter(Boolean),
        )
      }
    } else if (a === '--work-dir') opts.workDir = String(argv[++i] || '')
    else if (a === '--out-golden') opts.outGolden = String(argv[++i] || '')
    else if (a === '--max-decide-p99-us') {
      const v = Number(argv[++i])
      if (Number.isFinite(v) && v > 0) opts.maxDecideP99Us = v
    } else if (a === '--json') opts.json = true
    else if (a === '--keep-tmp') opts.keepTmp = true
    else if (a === '--check-guard') opts.checkGuard = true
    else if (a === '-h' || a === '--help') {
      console.log(
        [
          'Usage: node scripts/replay-scheduler.mjs [options]',
          '  --bin <path>               Path to compiled kin-scheduler binary',
          '  --stage <list>             all | comma-separated subset of 0,1,2,3,4 (default: all)',
          '  --work-dir <dir>           Isolated temp dir (default: os.tmpdir()/kin-replay-sched-*)',
          '  --out-golden <file>        Export Stage 4 golden live+projection snapshot JSON',
          '  --max-decide-p99-us <us>   Stage 3 decide_us P99 threshold in microseconds (default: 2000)',
          '  --check-guard              Run prod-path & host safety guard self-check only',
          '  --keep-tmp                 Preserve temp sandbox directory after exit',
          '  --json                     Print structured JSON report',
        ].join('\n'),
      )
      process.exit(0)
    }
  }
  return opts
}

/**
 * Lightweight zero-dependency HTTP/1.1 Keep-Alive client for isolated `kin-scheduler`.
 */
async function startIsolatedDaemon({ binPath, workDir, leaseTtlMs = 30_000, reapIntervalMs = 500, maxSockets = 512 }) {
  assertSafeReplayPath(workDir, { label: 'workDir' })
  fs.mkdirSync(workDir, { recursive: true })
  const token = crypto.randomBytes(24).toString('hex')
  const tokenPath = path.join(workDir, 'sched.token')
  const capFile = path.join(workDir, 'sched.cap.json')
  fs.writeFileSync(tokenPath, token, { mode: 0o600 })

  const useUds = process.platform !== 'win32'
  const socketPath = useUds ? path.join(workDir, 'sched.sock') : null
  const args = [
    '--token-file',
    tokenPath,
    '--cap-file',
    capFile,
    '--lease-ttl-ms',
    String(leaseTtlMs),
    '--reap-interval-ms',
    String(reapIntervalMs),
  ]
  if (useUds) {
    args.push('--socket', socketPath)
  } else {
    args.push('--listen', '127.0.0.1:0')
  }

  let stderrBuf = ''
  const child = spawn(binPath, args, {
    cwd: workDir,
    stdio: ['ignore', 'ignore', 'pipe'],
    env: {
      PATH: process.env.PATH || '',
      HOME: workDir,
      RUST_LOG: process.env.RUST_LOG || 'warn',
    },
  })
  child.stderr.on('data', (chunk) => {
    if (stderrBuf.length < 8192) stderrBuf += chunk.toString('utf8')
  })

  let tcpPort = null
  const deadline = Date.now() + 8_000
  while (Date.now() < deadline) {
    if (child.exitCode !== null) {
      throw new Error(`kin-scheduler exited early (code=${child.exitCode}): ${stderrBuf}`)
    }
    if (useUds) {
      if (fs.existsSync(socketPath)) break
    } else if (fs.existsSync(capFile)) {
      try {
        const cap = JSON.parse(fs.readFileSync(capFile, 'utf8'))
        const m = String(cap.listen_addr || cap.endpoint || '').match(/:(\d+)$/)
        if (m) {
          tcpPort = Number(m[1])
          break
        }
      } catch {}
    }
    await sleep(20)
  }

  const agent = new http.Agent({ keepAlive: true, maxSockets })

  function rawRequest(method, reqPath, body = null, { signal = null, timeoutMs = 15_000 } = {}) {
    return new Promise((resolve, reject) => {
      if (signal?.aborted) {
        const err = new Error('aborted')
        err.name = 'AbortError'
        return reject(err)
      }
      const payload = body == null ? null : Buffer.from(JSON.stringify(body), 'utf8')
      const headers = { [TOKEN_HEADER]: token }
      if (payload) {
        headers['content-type'] = 'application/json'
        headers['content-length'] = payload.length
      }
      const reqOpts = useUds
        ? { socketPath, path: reqPath, method, headers, agent, timeout: timeoutMs }
        : {
            host: assertSafeReplayHost('127.0.0.1'),
            port: tcpPort,
            path: reqPath,
            method,
            headers,
            agent,
            timeout: timeoutMs,
          }

      const t0 = performance.now()
      const req = http.request(reqOpts, (res) => {
        const chunks = []
        res.on('data', (c) => chunks.push(c))
        res.on('end', () => {
          const rttUs = Math.round((performance.now() - t0) * 1000)
          const text = Buffer.concat(chunks).toString('utf8')
          let json = null
          try {
            json = text ? JSON.parse(text) : null
          } catch {}
          resolve({ status: res.statusCode, headers: res.headers, json, text, rttUs })
        })
      })
      const onAbort = () => {
        req.destroy(Object.assign(new Error('aborted'), { name: 'AbortError' }))
      }
      signal?.addEventListener?.('abort', onAbort, { once: true })
      req.on('timeout', () => req.destroy(new Error(`scheduler request timeout ${method} ${reqPath}`)))
      req.on('error', (err) => {
        signal?.removeEventListener?.('abort', onAbort)
        reject(err)
      })
      req.on('close', () => signal?.removeEventListener?.('abort', onAbort))
      if (payload) req.write(payload)
      req.end()
    })
  }

  let healthy = false
  while (Date.now() < deadline) {
    try {
      const h = await rawRequest('GET', '/internal/v1/health')
      if (h.status === 200 && h.json?.ok) {
        healthy = true
        break
      }
    } catch {}
    await sleep(25)
  }
  if (!healthy) {
    child.kill('SIGKILL')
    throw new Error(`kin-scheduler failed health check within 8s: ${stderrBuf}`)
  }

  async function apiJson(method, reqPath, body = null, opts = {}) {
    const res = await rawRequest(method, reqPath, body, opts)
    if (res.status < 200 || res.status >= 300) {
      const err = new Error(`${method} ${reqPath} -> HTTP ${res.status}: ${res.text.slice(0, 300)}`)
      err.status = res.status
      err.json = res.json
      err.code = res.json?.error?.code || `http_${res.status}`
      err.retryAfterSec = res.json?.error?.retry_after_sec ?? Number(res.headers['retry-after'] || 0)
      err.rttUs = res.rttUs
      throw err
    }
    return { ...res.json, _rttUs: res.rttUs }
  }

  return {
    workDir,
    socketPath,
    token,
    rawRequest,
    health: () => apiJson('GET', '/internal/v1/health'),
    live: () => apiJson('GET', '/internal/v1/live'),
    bootstrap: (payload) => apiJson('POST', '/internal/v1/bootstrap', payload),
    syncConfig: (payload) => apiJson('POST', '/internal/v1/config/sync', payload),
    telemetry: (nodes) => apiJson('POST', '/internal/v1/nodes/telemetry', { nodes }),
    acquire: (payload, opts) => apiJson('POST', '/internal/v1/schedule/acquire', payload, opts),
    switchLease: (payload, opts) => apiJson('POST', '/internal/v1/schedule/switch', payload, opts),
    commit: (leaseId) => apiJson('POST', '/internal/v1/schedule/commit', { lease_id: leaseId }),
    release: (payload) =>
      apiJson(
        'POST',
        '/internal/v1/schedule/release',
        typeof payload === 'string' ? { lease_id: payload, outcome: 'ok' } : payload,
      ),
    explain: (payload) => apiJson('POST', '/internal/v1/schedule/explain', payload),
    unrest: (nodeKey, extra = {}) => apiJson('POST', '/internal/v1/admin/unrest', { node_key: nodeKey, ...extra }),
    async stop() {
      agent.destroy()
      if (child.exitCode === null) {
        child.kill('SIGTERM')
        await Promise.race([
          new Promise((resolve) => child.once('exit', resolve)),
          sleep(1_500).then(() => {
            if (child.exitCode === null) child.kill('SIGKILL')
          }),
        ])
      }
    },
  }
}

function makeNode({
  nodeType,
  id,
  provider,
  protocol = null,
  tier = 8,
  subWeight = 10,
  maxConc = 4,
  maxSess = 4,
  enabled = true,
  planTier = null,
  extra = {},
}) {
  const nodeKey = `${nodeType}:${id}`
  return {
    node_key: nodeKey,
    node_type: nodeType,
    node_id: id,
    provider,
    protocol,
    plan_tier: planTier,
    weight_tier_mode: 'manual',
    weight_tier: tier,
    sub_weight: subWeight,
    supported_models: [],
    capacity: {
      max_concurrency: maxConc,
      max_sessions: maxSess,
    },
    enabled,
    ...extra,
  }
}

function makeMember(node, order, { role = 'active', enabled = true } = {}) {
  return {
    node_key: node.node_key,
    node_type: node.node_type,
    node_id: node.node_id,
    enabled,
    member_role: role,
    member_order: order,
  }
}

function makePool({ id, mainPool, providerScope, strategy = 'balanced', members, extra = {} }) {
  return {
    id,
    slug: id,
    name: id,
    enabled: true,
    main_pool: mainPool,
    provider_scope: providerScope,
    intra_tier_strategy: strategy,
    session_queue_max: 64,
    session_queue_timeout_ms: 5_000,
    queue_wait_ms: 5_000,
    queue_max: 50,
    machine_sticky_enabled: true,
    machine_ttl_seconds: 604_800,
    session_sticky_enabled: true,
    session_ttl_seconds: 86_400,
    session_busy_wait_ms: 0,
    session_overflow_policy: 'spill_immediately',
    unbound_idle_first_window_seconds: 3_600,
    system_prompt_mode: providerScope === 'anthropic' ? 'inherit_global' : 'passthrough',
    members,
    ...extra,
  }
}

let globalReqSeq = 0
function makeAcquireReq({
  poolId,
  model,
  modelFamily,
  protocol,
  sessionId,
  machineId = null,
  configVersion = 1,
  epoch = 'ep_replay',
  extra = {},
}) {
  globalReqSeq += 1
  return {
    request_id: `replay_req_${globalReqSeq}`,
    attempt_no: 1,
    controller_epoch: epoch,
    min_config_version: configVersion,
    origin_pool_id: poolId,
    api_key_scope: {
      api_key_id: 'replay_key',
      pool_binding_mode: 'strict_pool',
      default_pool_id: poolId,
      allowed_pool_ids: [poolId],
    },
    model,
    model_family: modelFamily,
    protocol,
    machine_id: machineId,
    session_id: sessionId,
    session_id_source: 'caller',
    is_ephemeral_probe: false,
    no_queue: false,
    is_admin_diagnostic: false,
    exclude_nodes: [],
    ...extra,
  }
}

function findRankEntry(poolSummary, nodeKey) {
  const list = poolSummary?.nodes || poolSummary?.ranked_nodes || []
  return list.find((n) => n.node_key === nodeKey) || null
}

function assertTwoStatePoolSummary(poolSummary, label) {
  assert.ok(poolSummary, `${label}: main_pool summary missing in /internal/v1/live`)
  assert.ok(
    VALID_MAIN_POOLS.has(poolSummary.main_pool),
    `${label}: main_pool must be anthropic|openai|google, got ${poolSummary.main_pool}`,
  )
  const nodes = poolSummary.nodes || []
  assert.equal(
    poolSummary.available_count,
    poolSummary.unrestricted_count + poolSummary.restricted_count,
    `${label}: available_count must equal unrestricted + restricted`,
  )
  let seenRestricted = false
  let seenUnavailable = false
  let expectedRank = 0
  for (const n of nodes) {
    assert.ok(
      VALID_AVAILABILITY_STATES.has(n.availability_state),
      `${label}/${n.node_key}: availability_state must be 2-state ('available'|'unavailable'), got ${n.availability_state}`,
    )
    if (n.availability_state === 'available') {
      assert.equal(seenUnavailable, false, `${label}/${n.node_key}: available node appeared after unavailable node`)
      assert.equal(typeof n.rank, 'number', `${label}/${n.node_key}: available node MUST have numeric rank`)
      assert.equal(n.rank, expectedRank, `${label}/${n.node_key}: rank must be contiguous 0-based (${expectedRank})`)
      expectedRank += 1
      assert.notEqual(n.exclude_reason, 'full', `${label}/${n.node_key}: seats-full must not set exclude_reason='full'`)
      for (const r of n.restrict_reasons || []) {
        assert.ok(VALID_RESTRICT_REASONS.has(r), `${label}/${n.node_key}: unknown restrict_reason '${r}'`)
      }
      if (n.restricted) {
        seenRestricted = true
        assert.ok(
          Array.isArray(n.restrict_reasons) && n.restrict_reasons.length > 0,
          `${label}/${n.node_key}: restricted node must report restrict_reasons`,
        )
      } else {
        assert.equal(
          seenRestricted,
          false,
          `${label}/${n.node_key}: unrestricted node appeared AFTER a restricted node (sink ordering violated)`,
        )
      }
    } else {
      seenUnavailable = true
      assert.equal(n.restricted, false, `${label}/${n.node_key}: unavailable node must have restricted=false`)
      assert.equal(n.rank, null, `${label}/${n.node_key}: unavailable node must have rank=null`)
      assert.ok(
        Array.isArray(n.unavailable_reasons) && n.unavailable_reasons.length > 0,
        `${label}/${n.node_key}: unavailable node must report unavailable_reasons`,
      )
      for (const r of n.unavailable_reasons) {
        assert.ok(VALID_UNAVAILABLE_REASONS.has(r), `${label}/${n.node_key}: unknown unavailable_reason '${r}'`)
      }
    }
  }
}

/**
 * Stage 0: Verify prod-path & non-loopback host safety guards reject every single-cause violation.
 */
async function runStage0GuardSelfCheck() {
  const checks = []
  const mustRejectPaths = [
    ['repo vms/', path.join(REPO_ROOT, 'vms')],
    ['repo vms file', path.join(REPO_ROOT, 'vms', 'slot-01.json')],
    ['repo data/', path.join(REPO_ROOT, 'data', 'kin.db')],
    ['repo .local/', path.join(REPO_ROOT, '.local', 'vault')],
    ['system /opt/', '/opt/vm2api/data'],
    ['system /etc/', '/etc/vm2api/config.json'],
    ['system /var/lib/', '/var/lib/vm2api/state'],
    ['home ~/.claude', path.join(os.homedir(), '.claude', 'creds.json')],
    ['home ~/.codex', path.join(os.homedir(), '.codex', 'auth.json')],
  ]
  for (const [desc, bad] of mustRejectPaths) {
    assert.throws(() => assertSafeReplayPath(bad), /Refusing unsafe replay/, `guard must reject ${desc}: ${bad}`)
  }

  // Env-configured live data dir guard (single-cause test)
  const customLiveDir = path.join(os.tmpdir(), 'kin-fake-live-env-dir')
  assert.throws(
    () => assertSafeReplayPath(path.join(customLiveDir, 'sub'), { env: { VM2API_DATA_DIR: customLiveDir } }),
    /Refusing unsafe replay.*VM2API_DATA_DIR/,
    'guard must reject path inside VM2API_DATA_DIR',
  )

  const mustRejectHosts = ['198.51.100.1', '203.0.113.10', '10.0.0.5', '2001:db8::1', 'example.com', '']
  for (const host of mustRejectHosts) {
    assert.throws(
      () => assertSafeReplayHost(host),
      /Refusing unsafe replay target host/,
      `host guard must reject ${host}`,
    )
  }

  for (const okHost of ['127.0.0.1', 'localhost', '::1', '[::1]']) {
    assert.ok(LOOPBACK_HOSTS.has(assertSafeReplayHost(okHost)), `loopback host ${okHost} must be accepted`)
  }
  const safeTmp = assertSafeReplayPath(path.join(os.tmpdir(), 'kin-replay-guard-ok'))
  assert.ok(safeTmp.length > 0)

  checks.push({
    id: 'S0.1',
    name: 'Prod-path & loopback-only host guard fail-closed (single-cause counterexamples)',
    ok: true,
    detail: `rejected ${mustRejectPaths.length} paths + env-dir + ${mustRejectHosts.length} non-loopback hosts`,
  })
  return { stage: 0, title: 'Prod-Path & Loopback Safety Guard', ok: true, checks }
}

/**
 * Stage 1: 3 Pools (Anthropic / OpenAI / Google) x 2 States (available [restricted sunk] vs unavailable)
 * + Native business gates (Anthropic quota/exhaustion/fable/large-cold/daily-session, Codex quota, Gemini model_group)
 * + Automatic recovery back to unrestricted.
 */
async function runStage1ThreePoolTwoState({ binPath, sandboxRoot }) {
  const checks = []
  const daemon = await startIsolatedDaemon({
    binPath,
    workDir: path.join(sandboxRoot, 'stage1'),
  })
  try {
    const antNodes = [
      makeNode({
        nodeType: 'claude_vm',
        id: 'ant-t9-ok',
        provider: 'anthropic',
        tier: 9,
        subWeight: 20,
        maxConc: 2,
        maxSess: 2,
        planTier: 'max',
      }),
      makeNode({
        nodeType: 'claude_vm',
        id: 'ant-t9-seats',
        provider: 'anthropic',
        tier: 9,
        subWeight: 20,
        maxConc: 1,
        maxSess: 1,
        planTier: 'max',
      }),
      makeNode({
        nodeType: 'claude_vm',
        id: 'ant-t9-429',
        provider: 'anthropic',
        tier: 9,
        subWeight: 20,
        maxConc: 2,
        maxSess: 2,
        planTier: 'max',
      }),
      makeNode({
        nodeType: 'claude_vm',
        id: 'ant-t9-pro-quota',
        provider: 'anthropic',
        tier: 9,
        subWeight: 20,
        maxConc: 2,
        maxSess: 2,
        planTier: 'pro',
      }),
      makeNode({
        nodeType: 'claude_vm',
        id: 'ant-t9-rest',
        provider: 'anthropic',
        tier: 9,
        subWeight: 20,
        maxConc: 2,
        maxSess: 2,
        planTier: 'max',
      }),
      makeNode({
        nodeType: 'claude_vm',
        id: 'ant-t9-crit',
        provider: 'anthropic',
        tier: 9,
        subWeight: 20,
        maxConc: 2,
        maxSess: 2,
        planTier: 'max',
      }),
      makeNode({
        nodeType: 'claude_vm',
        id: 'ant-t8-ok',
        provider: 'anthropic',
        tier: 8,
        subWeight: 10,
        maxConc: 4,
        maxSess: 4,
        planTier: 'max',
      }),
      makeNode({
        nodeType: 'claude_vm',
        id: 'ant-dead-off',
        provider: 'anthropic',
        tier: 10,
        subWeight: 20,
        enabled: false,
        planTier: 'max',
      }),
      makeNode({
        nodeType: 'claude_vm',
        id: 'ant-dead-proxy',
        provider: 'anthropic',
        tier: 10,
        subWeight: 20,
        planTier: 'max',
      }),
      makeNode({
        nodeType: 'claude_vm',
        id: 'ant-dead-auth',
        provider: 'anthropic',
        tier: 10,
        subWeight: 20,
        planTier: 'max',
      }),
      makeNode({
        nodeType: 'claude_vm',
        id: 'ant-dead-offline',
        provider: 'anthropic',
        tier: 10,
        subWeight: 20,
        planTier: 'max',
      }),
      makeNode({
        nodeType: 'claude_vm',
        id: 'ant-dead-ban',
        provider: 'anthropic',
        tier: 10,
        subWeight: 20,
        planTier: 'max',
      }),
    ]
    const oaiNodes = [
      makeNode({
        nodeType: 'codex_vm',
        id: 'oai-t9-ok',
        provider: 'openai',
        protocol: 'openai',
        tier: 9,
        subWeight: 20,
        maxConc: 2,
        maxSess: 2,
      }),
      makeNode({
        nodeType: 'codex_vm',
        id: 'oai-t9-quota',
        provider: 'openai',
        protocol: 'openai',
        tier: 9,
        subWeight: 20,
        maxConc: 2,
        maxSess: 2,
      }),
      makeNode({
        nodeType: 'codex_vm',
        id: 'oai-t8-ok',
        provider: 'openai',
        protocol: 'openai',
        tier: 8,
        subWeight: 10,
        maxConc: 2,
        maxSess: 2,
      }),
      makeNode({
        nodeType: 'codex_vm',
        id: 'oai-dead-off',
        provider: 'openai',
        protocol: 'openai',
        tier: 10,
        subWeight: 20,
        enabled: false,
      }),
    ]
    const gooNodes = [
      makeNode({
        nodeType: 'gemini_env',
        id: 'goo-t9-ok',
        provider: 'google',
        protocol: 'google.gemini',
        tier: 9,
        subWeight: 20,
        maxConc: 2,
        maxSess: 2,
      }),
      makeNode({
        nodeType: 'gemini_env',
        id: 'goo-t9-grp',
        provider: 'google',
        protocol: 'google.gemini',
        tier: 9,
        subWeight: 20,
        maxConc: 2,
        maxSess: 2,
      }),
      makeNode({
        nodeType: 'gemini_env',
        id: 'goo-t8-ok',
        provider: 'google',
        protocol: 'google.gemini',
        tier: 8,
        subWeight: 10,
        maxConc: 2,
        maxSess: 2,
      }),
      makeNode({
        nodeType: 'gemini_env',
        id: 'goo-dead-off',
        provider: 'google',
        protocol: 'google.gemini',
        tier: 10,
        subWeight: 20,
        enabled: false,
      }),
    ]

    const snap = {
      config_version: 1,
      codex_quota: { limit_5h: 0.9, limit_7d: 0.95 },
      anthropic_quota: {
        tiers: {
          default: { limit_5h: 0.95, limit_7d: 0.95, max_concurrency: 0, max_rpm: 0 },
          pro: { limit_5h: 0.9, limit_7d: 0.95, max_concurrency: 0, max_rpm: 0 },
          max: { limit_5h: 0.95, limit_7d: 0.95, max_concurrency: 0, max_rpm: 0 },
        },
        quota: {
          fable_requires_max: true,
          block_on_5h: true,
          block_on_7d: true,
          exhaustion_guard: true,
          exhaustion_guard_new_session: 0.85,
          exhaustion_guard_stop: 0.95,
          gate_overshoot: 0.05,
          guard_large_cold: true,
          critical_band: 0.1,
          large_cold_uncached_tokens: 100_000,
          daily_session_gate: {
            enabled: true,
            reset_timezone: 'UTC',
            tier_limits: { default: 20, pro: 1, max: 20, max_5x: 20, max_20x: 20 },
          },
        },
      },
      pools: [
        makePool({
          id: '__virtual_claude__',
          mainPool: 'anthropic',
          providerScope: 'anthropic',
          strategy: 'balanced',
          members: antNodes.map((n, i) => makeMember(n, i + 1)),
          extra: { queue_wait_ms: 200 },
        }),
        makePool({
          id: '__virtual_codex__',
          mainPool: 'openai',
          providerScope: 'openai',
          strategy: 'balanced',
          members: oaiNodes.map((n, i) => makeMember(n, i + 1)),
          extra: { queue_wait_ms: 200 },
        }),
        makePool({
          id: '__virtual_gemini__',
          mainPool: 'google',
          providerScope: 'google',
          strategy: 'balanced',
          members: gooNodes.map((n, i) => makeMember(n, i + 1)),
          extra: { queue_wait_ms: 200 },
        }),
      ],
      nodes: [...antNodes, ...oaiNodes, ...gooNodes],
    }

    const nowMs = Date.now()
    await daemon.bootstrap({
      controller_epoch: 'ep_s1',
      role: 'leader',
      config_version: 1,
      config_snapshot: snap,
      active_penalties: [
        {
          node_key: 'claude_vm:ant-dead-ban',
          node_type: 'claude_vm',
          node_id: 'ant-dead-ban',
          model_scope: '*',
          reason: 'permanent_ban',
          cooldown_until_ms: 0,
          ladder_step: 5,
          permanent: true,
          updated_at_ms: nowMs,
        },
      ],
      initial_telemetry: [
        { node_key: 'claude_vm:ant-dead-proxy', proxy_ready: false },
        { node_key: 'claude_vm:ant-dead-auth', schedulable: false, unschedulable_reason: 'oauth_revoked' },
        { node_key: 'claude_vm:ant-dead-offline', schedulable: false, unschedulable_reason: 'node_offline' },
        { node_key: 'claude_vm:ant-t9-rest', active_hours_ok: false },
        { node_key: 'claude_vm:ant-t9-pro-quota', quota_util_5h_pct: 96.0 },
        { node_key: 'claude_vm:ant-t9-crit', quota_util_5h_pct: 88.0 },
        { node_key: 'codex_vm:oai-t9-quota', quota_util_5h_pct: 96.0 },
        {
          node_key: 'gemini_env:goo-t9-grp',
          model_group_quotas: {
            'gemini-pro': { remaining_fraction: 0.0, exhausted: true, reset_at_ms: nowMs + 300_000 },
            'gemini-flash': { remaining_fraction: 0.9, exhausted: false, reset_at_ms: nowMs + 300_000 },
          },
        },
      ],
    })

    // 1.1 Seats-full: hold 1/1 seat on ant-t9-seats; trigger 429 on ant-t9-429
    const holdSeats = await daemon.acquire(
      makeAcquireReq({
        poolId: '__virtual_claude__',
        model: 'claude-sonnet-4-6',
        modelFamily: 'claude',
        protocol: 'anthropic',
        sessionId: 's1-hold-seats',
        epoch: 'ep_s1',
        extra: { is_admin_diagnostic: true, pin_node_key: 'claude_vm:ant-t9-seats' },
      }),
    )
    const hit429 = await daemon.acquire(
      makeAcquireReq({
        poolId: '__virtual_claude__',
        model: 'claude-sonnet-4-6',
        modelFamily: 'claude',
        protocol: 'anthropic',
        sessionId: 's1-hit-429',
        epoch: 'ep_s1',
        extra: { is_admin_diagnostic: true, pin_node_key: 'claude_vm:ant-t9-429' },
      }),
    )
    await daemon.release({
      lease_id: hit429.lease_id,
      outcome: 'error',
      http_status: 429,
      error_class: 'rate_limit429',
      retry_after_sec: 30,
    })

    const live1 = await daemon.live()
    assert.ok(live1.main_pools, 'live snapshot must contain main_pools map')
    assertTwoStatePoolSummary(live1.main_pools.anthropic, 'S1/anthropic')
    assertTwoStatePoolSummary(live1.main_pools.openai, 'S1/openai')
    assertTwoStatePoolSummary(live1.main_pools.google, 'S1/google')

    // Verify Tier-9 restricted nodes sink BELOW Tier-8 unrestricted nodes!
    const antT8 = findRankEntry(live1.main_pools.anthropic, 'claude_vm:ant-t8-ok')
    const antSeats = findRankEntry(live1.main_pools.anthropic, 'claude_vm:ant-t9-seats')
    const ant429 = findRankEntry(live1.main_pools.anthropic, 'claude_vm:ant-t9-429')
    const antQuota = findRankEntry(live1.main_pools.anthropic, 'claude_vm:ant-t9-pro-quota')
    const antRest = findRankEntry(live1.main_pools.anthropic, 'claude_vm:ant-t9-rest')
    const antCrit = findRankEntry(live1.main_pools.anthropic, 'claude_vm:ant-t9-crit')

    assert.equal(antT8.availability_state, 'available')
    assert.equal(antT8.restricted, false)
    for (const [name, entry, expectedReason] of [
      ['ant-t9-seats', antSeats, 'seats_full'],
      ['ant-t9-429', ant429, 'rate_limited_429'],
      ['ant-t9-pro-quota', antQuota, 'quota_gate_reached'],
      ['ant-t9-rest', antRest, 'active_hours_rest'],
      ['ant-t9-crit', antCrit, 'new_sessions_blocked'],
    ]) {
      assert.equal(entry.availability_state, 'available', `${name} must remain available`)
      assert.equal(entry.restricted, true, `${name} must have restricted=true`)
      assert.ok(
        entry.restrict_reasons.includes(expectedReason),
        `${name} must include restrict_reason=${expectedReason}, got ${JSON.stringify(entry.restrict_reasons)}`,
      )
      assert.ok(
        entry.rank > antT8.rank,
        `Tier 9 restricted ${name} (rank=${entry.rank}) MUST sink below Tier 8 unrestricted ant-t8-ok (rank=${antT8.rank})`,
      )
    }

    // Verify all hard-down categories map to `unavailable` with specific unavailable_reasons
    for (const [key, expectedReason] of [
      ['claude_vm:ant-dead-off', 'disabled'],
      ['claude_vm:ant-dead-proxy', 'proxy_not_ready'],
      ['claude_vm:ant-dead-auth', 'auth_dead'],
      ['claude_vm:ant-dead-offline', 'offline'],
      ['claude_vm:ant-dead-ban', 'permanent_ban'],
    ]) {
      const deadEntry = findRankEntry(live1.main_pools.anthropic, key)
      assert.equal(deadEntry.availability_state, 'unavailable', `${key} must be unavailable`)
      assert.equal(deadEntry.restricted, false, `${key} unavailable node must have restricted=false`)
      assert.equal(deadEntry.rank, null, `${key} unavailable node must have rank=null`)
      assert.ok(
        deadEntry.unavailable_reasons.includes(expectedReason),
        `${key} must include unavailable_reason=${expectedReason}, got ${JSON.stringify(deadEntry.unavailable_reasons)}`,
      )
    }

    checks.push({
      id: 'S1.1',
      name: 'Anthropic 2-state + Tier-9 restricted sinks below Tier-8 + 5 unavailable categories',
      ok: true,
      detail: `ant-t8 rank=${antT8.rank} < seats=${antSeats.rank},429=${ant429.rank},quota=${antQuota.rank},rest=${antRest.rank},crit=${antCrit.rank}; disabled/proxy/auth/offline/ban=unavailable`,
    })

    // 1.2 OpenAI native Codex quota gate stays available+restricted sunk below Tier 8
    const oaiT8 = findRankEntry(live1.main_pools.openai, 'codex_vm:oai-t8-ok')
    const oaiQuota = findRankEntry(live1.main_pools.openai, 'codex_vm:oai-t9-quota')
    const oaiDead = findRankEntry(live1.main_pools.openai, 'codex_vm:oai-dead-off')
    assert.equal(oaiQuota.availability_state, 'available')
    assert.equal(oaiQuota.restricted, true)
    assert.ok(oaiQuota.restrict_reasons.includes('quota_gate_reached'))
    assert.ok(oaiQuota.rank > oaiT8.rank, 'Codex Tier 9 quota-gated must sink below Tier 8 unrestricted')
    assert.equal(oaiDead.availability_state, 'unavailable')
    assert.ok(oaiDead.unavailable_reasons.includes('disabled'))
    const oaiAcq = await daemon.acquire(
      makeAcquireReq({
        poolId: '__virtual_codex__',
        model: 'gpt-5.4',
        modelFamily: 'openai',
        protocol: 'openai',
        sessionId: 's1-oai-pick',
        epoch: 'ep_s1',
      }),
    )
    assert.equal(oaiAcq.selected_node.node_key, 'codex_vm:oai-t9-ok')
    await daemon.release(oaiAcq.lease_id)

    checks.push({
      id: 'S1.2',
      name: 'OpenAI Codex native quota gate stays available+restricted & sunk',
      ok: true,
      detail: `oai-t8 rank=${oaiT8.rank} < oai-t9-quota rank=${oaiQuota.rank}; acquire picked oai-t9-ok`,
    })

    // 1.3 Google Gemini native model_group_quotas isolation, 3P bypass, and no-probeOne on quota_exhausted
    const gooProExcl = await daemon.acquire(
      makeAcquireReq({
        poolId: '__virtual_gemini__',
        model: 'gemini-2.5-pro',
        modelFamily: 'gemini',
        protocol: 'google.gemini',
        sessionId: 's1-goo-pro',
        epoch: 'ep_s1',
        extra: { model_group: 'gemini-pro', exclude_nodes: ['gemini_env:goo-t9-ok'] },
      }),
    )
    assert.equal(
      gooProExcl.selected_node.node_key,
      'gemini_env:goo-t8-ok',
      'exhausted gemini-pro group must skip goo-t9-grp to goo-t8-ok',
    )
    await daemon.release(gooProExcl.lease_id)

    const gooFlash = await daemon.acquire(
      makeAcquireReq({
        poolId: '__virtual_gemini__',
        model: 'gemini-2.5-flash',
        modelFamily: 'gemini',
        protocol: 'google.gemini',
        sessionId: 's1-goo-flash',
        epoch: 'ep_s1',
        extra: { model_group: 'gemini-flash', exclude_nodes: ['gemini_env:goo-t9-ok'] },
      }),
    )
    assert.equal(
      gooFlash.selected_node.node_key,
      'gemini_env:goo-t9-grp',
      'healthy gemini-flash group on goo-t9-grp must remain schedulable',
    )
    await daemon.release(gooFlash.lease_id)

    const goo3p = await daemon.acquire(
      makeAcquireReq({
        poolId: '__virtual_gemini__',
        model: 'ag-claude-sonnet-4-6',
        modelFamily: 'claude',
        protocol: 'anthropic',
        sessionId: 's1-goo-3p',
        epoch: 'ep_s1',
        extra: { model_group: 'gemini-pro', bypass_model_group_quota: true, exclude_nodes: ['gemini_env:goo-t9-ok'] },
      }),
    )
    assert.equal(
      goo3p.selected_node.node_key,
      'gemini_env:goo-t9-grp',
      '3P bypass_model_group_quota must still admit goo-t9-grp',
    )
    await daemon.release(goo3p.lease_id)

    // When only exhausted goo-t9-grp remains for gemini-pro, must NOT probeOne!
    let gooAllExhaustedErr = null
    try {
      const unexpected = await daemon.acquire(
        makeAcquireReq({
          poolId: '__virtual_gemini__',
          model: 'gemini-2.5-pro',
          modelFamily: 'gemini',
          protocol: 'google.gemini',
          sessionId: 's1-goo-no-probe',
          epoch: 'ep_s1',
          extra: {
            model_group: 'gemini-pro',
            no_queue: true,
            exclude_nodes: ['gemini_env:goo-t9-ok', 'gemini_env:goo-t8-ok'],
          },
        }),
      )
      await daemon.release(unexpected.lease_id)
    } catch (err) {
      gooAllExhaustedErr = err
    }
    assert.ok(gooAllExhaustedErr, 'Gemini quota_exhausted model group must reject instead of probeOne')

    checks.push({
      id: 'S1.3',
      name: 'Google Gemini native model_group_quotas isolation, 3P bypass & no-probeOne',
      ok: true,
      detail: `gemini-pro skipped goo-t9-grp; flash & 3P admitted; all-exhausted rejected (${gooAllExhaustedErr.code})`,
    })

    // 1.4 Anthropic native business gates: exhaustion_guard (continuing vs new), large_cold, Fable Max, daily_session_gate
    // Continuing session exempt on ant-t9-crit (88% 5h in critical band), while large_cold rejects it!
    const critContinuing = await daemon.acquire(
      makeAcquireReq({
        poolId: '__virtual_claude__',
        model: 'claude-sonnet-4-6',
        modelFamily: 'claude',
        protocol: 'anthropic',
        sessionId: 's1-crit-cont',
        epoch: 'ep_s1',
        extra: {
          no_queue: true,
          continuing_node_keys: ['claude_vm:ant-t9-crit'],
          exclude_nodes: [
            'claude_vm:ant-t9-ok',
            'claude_vm:ant-t9-seats',
            'claude_vm:ant-t9-429',
            'claude_vm:ant-t9-pro-quota',
            'claude_vm:ant-t9-rest',
            'claude_vm:ant-t8-ok',
          ],
        },
      }),
    )
    assert.equal(
      critContinuing.selected_node.node_key,
      'claude_vm:ant-t9-crit',
      'continuing session must be exempted on critical-band ant-t9-crit',
    )
    await daemon.release(critContinuing.lease_id)

    let largeColdErr = null
    try {
      const unexpected = await daemon.acquire(
        makeAcquireReq({
          poolId: '__virtual_claude__',
          model: 'claude-sonnet-4-6',
          modelFamily: 'claude',
          protocol: 'anthropic',
          sessionId: 's1-large-cold-new',
          epoch: 'ep_s1',
          extra: {
            no_queue: true,
            is_large_cold: true,
            estimated_uncached_tokens: 150_000,
            exclude_nodes: [
              'claude_vm:ant-t9-ok',
              'claude_vm:ant-t9-seats',
              'claude_vm:ant-t9-429',
              'claude_vm:ant-t9-pro-quota',
              'claude_vm:ant-t9-rest',
              'claude_vm:ant-t8-ok',
            ],
          },
        }),
      )
      await daemon.release(unexpected.lease_id)
    } catch (err) {
      largeColdErr = err
    }
    assert.ok(largeColdErr, 'large_cold request on critical-band-only candidate must be rejected')

    // Recover restricted nodes across all 3 pools
    await daemon.telemetry([
      { node_key: 'claude_vm:ant-t9-pro-quota', quota_util_5h_pct: 10.0 },
      { node_key: 'claude_vm:ant-t9-rest', active_hours_ok: true },
      { node_key: 'claude_vm:ant-t9-crit', quota_util_5h_pct: 10.0 },
      { node_key: 'codex_vm:oai-t9-quota', quota_util_5h_pct: 10.0 },
      {
        node_key: 'gemini_env:goo-t9-grp',
        model_group_quotas: {
          'gemini-pro': { remaining_fraction: 0.95, exhausted: false, reset_at_ms: Date.now() + 300_000 },
        },
      },
    ])
    await daemon.release(holdSeats.lease_id)
    await daemon.unrest('claude_vm:ant-t9-429')

    // Fable Max gate: skips recovered Tier-9 Pro to Tier-8 Max; when all Max excluded -> 429
    const fableAcq = await daemon.acquire(
      makeAcquireReq({
        poolId: '__virtual_claude__',
        model: 'claude-fable-5',
        modelFamily: 'claude',
        protocol: 'anthropic',
        sessionId: 's1-fable',
        epoch: 'ep_s1',
        extra: {
          is_fable_model: true,
          exclude_nodes: [
            'claude_vm:ant-t9-ok',
            'claude_vm:ant-t9-seats',
            'claude_vm:ant-t9-429',
            'claude_vm:ant-t9-rest',
            'claude_vm:ant-t9-crit',
          ],
        },
      }),
    )
    assert.equal(
      fableAcq.selected_node.node_key,
      'claude_vm:ant-t8-ok',
      'Fable must skip Tier-9 Pro node and land on Tier-8 Max node',
    )
    await daemon.release(fableAcq.lease_id)

    let fableNoMaxErr = null
    try {
      const unexpected = await daemon.acquire(
        makeAcquireReq({
          poolId: '__virtual_claude__',
          model: 'claude-fable-5',
          modelFamily: 'claude',
          protocol: 'anthropic',
          sessionId: 's1-fable-no-max',
          epoch: 'ep_s1',
          extra: {
            no_queue: true,
            is_fable_model: true,
            exclude_nodes: [
              'claude_vm:ant-t9-ok',
              'claude_vm:ant-t9-seats',
              'claude_vm:ant-t9-429',
              'claude_vm:ant-t9-rest',
              'claude_vm:ant-t9-crit',
              'claude_vm:ant-t8-ok',
            ],
          },
        }),
      )
      await daemon.release(unexpected.lease_id)
    } catch (err) {
      fableNoMaxErr = err
    }
    assert.ok(fableNoMaxErr, 'Fable with only Pro candidate must be rejected (fable_requires_max)')
    assert.equal(
      fableNoMaxErr.code,
      'pool_exhausted',
      `expected pool_exhausted from Rust IPC, got ${fableNoMaxErr.code}`,
    )
    const fableExcl = (fableNoMaxErr.json?.error?.explain?.excluded || []).find(
      (e) => e.node === 'claude_vm:ant-t9-pro-quota',
    )
    assert.equal(
      fableExcl?.detail,
      'fable_requires_max',
      `expected Rust explain detail 'fable_requires_max' on Pro node, got ${JSON.stringify(fableExcl)}`,
    )

    // Daily session gate on Pro (tier_limits.pro = 1): push daily_sessions_used=1 -> new session skips to ant-t8-ok
    await daemon.telemetry([{ node_key: 'claude_vm:ant-t9-pro-quota', daily_sessions_used: 1 }])
    const dailySkip = await daemon.acquire(
      makeAcquireReq({
        poolId: '__virtual_claude__',
        model: 'claude-sonnet-4-6',
        modelFamily: 'claude',
        protocol: 'anthropic',
        sessionId: 's1-daily-gate-new',
        epoch: 'ep_s1',
        extra: {
          no_queue: true,
          exclude_nodes: [
            'claude_vm:ant-t9-ok',
            'claude_vm:ant-t9-seats',
            'claude_vm:ant-t9-429',
            'claude_vm:ant-t9-rest',
            'claude_vm:ant-t9-crit',
          ],
        },
      }),
    )
    assert.equal(
      dailySkip.selected_node.node_key,
      'claude_vm:ant-t8-ok',
      'daily_session_gate saturated Pro node must be skipped for new session',
    )
    await daemon.release(dailySkip.lease_id)
    await daemon.telemetry([{ node_key: 'claude_vm:ant-t9-pro-quota', daily_sessions_used: 0 }])

    checks.push({
      id: 'S1.4',
      name: 'Anthropic native gates (exhaustion_guard continuing, large_cold, fable_requires_max, daily_session_gate)',
      ok: true,
      detail: `continuing=admitted, large_cold=${largeColdErr.code}, fable_no_max=${fableNoMaxErr.code}(${fableExcl?.detail}), daily_gate=skipped-to-t8`,
    })

    // 1.5 Verify automatic recovery back to unrestricted ahead of Tier 8 across all 3 pools!
    const live2 = await daemon.live()
    assertTwoStatePoolSummary(live2.main_pools.anthropic, 'S1/anthropic-recovered')
    assertTwoStatePoolSummary(live2.main_pools.openai, 'S1/openai-recovered')
    assertTwoStatePoolSummary(live2.main_pools.google, 'S1/google-recovered')
    const antT8After = findRankEntry(live2.main_pools.anthropic, 'claude_vm:ant-t8-ok')
    for (const key of [
      'claude_vm:ant-t9-seats',
      'claude_vm:ant-t9-429',
      'claude_vm:ant-t9-pro-quota',
      'claude_vm:ant-t9-rest',
      'claude_vm:ant-t9-crit',
    ]) {
      const entry = findRankEntry(live2.main_pools.anthropic, key)
      assert.equal(entry.restricted, false, `${key} must recover to restricted=false`)
      assert.ok(entry.rank < antT8After.rank, `recovered Tier 9 ${key} must rank ahead of Tier 8`)
    }
    const oaiQuotaAfter = findRankEntry(live2.main_pools.openai, 'codex_vm:oai-t9-quota')
    const oaiT8After = findRankEntry(live2.main_pools.openai, 'codex_vm:oai-t8-ok')
    assert.equal(oaiQuotaAfter.restricted, false)
    assert.ok(oaiQuotaAfter.rank < oaiT8After.rank)

    const gooProRec = await daemon.acquire(
      makeAcquireReq({
        poolId: '__virtual_gemini__',
        model: 'gemini-2.5-pro',
        modelFamily: 'gemini',
        protocol: 'google.gemini',
        sessionId: 's1-goo-pro-rec',
        epoch: 'ep_s1',
        extra: { model_group: 'gemini-pro', exclude_nodes: ['gemini_env:goo-t9-ok'] },
      }),
    )
    assert.equal(
      gooProRec.selected_node.node_key,
      'gemini_env:goo-t9-grp',
      'recovered goo-t9-grp must re-admit gemini-pro',
    )
    await daemon.release(gooProRec.lease_id)

    checks.push({
      id: 'S1.5',
      name: 'Full automatic recovery back to unrestricted across all 3 pools',
      ok: true,
      detail: 'seats/429/quota/rest/crit/codex/gemini-group all recovered ahead of Tier 8',
    })
    return { stage: 1, title: '3 Pools x 2 States & Restricted Sink + Native Gates + Auto-Recovery', ok: true, checks }
  } finally {
    await daemon.stop()
  }
}

/**
 * Stage 2: Strict Priority Tiers + Same-Priority Weight + Web Strategies (`balanced` / `fill` / `cache_first`).
 */
async function runStage2PriorityWeightStrategies({ binPath, sandboxRoot }) {
  const checks = []
  const daemon = await startIsolatedDaemon({
    binPath,
    workDir: path.join(sandboxRoot, 'stage2'),
  })
  try {
    let ver = 0
    // Deliberately place w10 at member_order=1 (`a-t9-w10`) and w30 at member_order=2 (`z-t9-w30`)
    // so `fill` packing w30 first proves `sub_weight DESC` drove selection (not member_order/node_key!).
    const buildStrategyNodes = (prefix, nodeType, provider, protocol, cap = 4) => [
      makeNode({
        nodeType,
        id: `${prefix}-a-t9-w10`,
        provider,
        protocol,
        tier: 9,
        subWeight: 10,
        maxConc: cap,
        maxSess: cap,
      }),
      makeNode({
        nodeType,
        id: `${prefix}-z-t9-w30`,
        provider,
        protocol,
        tier: 9,
        subWeight: 30,
        maxConc: cap,
        maxSess: cap,
      }),
      makeNode({
        nodeType,
        id: `${prefix}-t7-w100`,
        provider,
        protocol,
        tier: 7,
        subWeight: 100,
        maxConc: 8,
        maxSess: 8,
      }),
    ]

    const syncStrategyPool = async ({ poolId, mainPool, providerScope, strategy, nodes }) => {
      ver += 1
      const snap = {
        config_version: ver,
        pools: [
          makePool({
            id: poolId,
            mainPool,
            providerScope,
            strategy,
            members: nodes.map((n, i) => makeMember(n, i + 1)),
          }),
        ],
        nodes,
      }
      if (ver === 1) {
        await daemon.bootstrap({
          controller_epoch: 'ep_s2',
          role: 'leader',
          config_version: ver,
          config_snapshot: snap,
        })
      } else {
        await daemon.syncConfig({ config_version: ver, config_snapshot: snap })
      }
      return ver
    }

    // 2.1 `balanced`: serial 40 reqs (same machine_id -> proves no L2 hijack) + concurrent 8 reqs + full Tier-9 spillover
    const balNodes = buildStrategyNodes('bal', 'claude_vm', 'anthropic', null, 8)
    const vBal = await syncStrategyPool({
      poolId: '__virtual_claude__',
      mainPool: 'anthropic',
      providerScope: 'anthropic',
      strategy: 'balanced',
      nodes: balNodes,
    })
    const serialCounts = new Map()
    for (let i = 0; i < 40; i += 1) {
      const r = await daemon.acquire(
        makeAcquireReq({
          poolId: '__virtual_claude__',
          model: 'claude-sonnet-4-6',
          modelFamily: 'claude',
          protocol: 'anthropic',
          sessionId: `s2-bal-serial-${i}`,
          machineId: 'shared-machine-no-hijack',
          configVersion: vBal,
          epoch: 'ep_s2',
        }),
      )
      serialCounts.set(r.selected_node.node_key, (serialCounts.get(r.selected_node.node_key) || 0) + 1)
      await daemon.commit(r.lease_id)
      await daemon.release(r.lease_id)
    }
    const w30Serial = serialCounts.get('claude_vm:bal-z-t9-w30') || 0
    const w10Serial = serialCounts.get('claude_vm:bal-a-t9-w10') || 0
    const t7Serial = serialCounts.get('claude_vm:bal-t7-w100') || 0
    assert.equal(t7Serial, 0, `balanced serial must never invert to Tier 7 (got ${t7Serial})`)
    assert.ok(
      w30Serial >= 28 && w30Serial <= 32 && w10Serial >= 8 && w10Serial <= 12,
      `balanced 30:10 serial must be ~30:10 (no L2 machine hijack), got ${w30Serial}:${w10Serial}`,
    )

    // Concurrent 8 held requests under balanced + spillover on #17 after filling all 16 Tier-9 seats
    const heldBal = []
    const concCounts = new Map()
    for (let i = 0; i < 8; i += 1) {
      const r = await daemon.acquire(
        makeAcquireReq({
          poolId: '__virtual_claude__',
          model: 'claude-sonnet-4-6',
          modelFamily: 'claude',
          protocol: 'anthropic',
          sessionId: `s2-bal-conc-${i}`,
          configVersion: vBal,
          epoch: 'ep_s2',
        }),
      )
      heldBal.push(r.lease_id)
      concCounts.set(r.selected_node.node_key, (concCounts.get(r.selected_node.node_key) || 0) + 1)
    }
    const w30Conc = concCounts.get('claude_vm:bal-z-t9-w30') || 0
    const w10Conc = concCounts.get('claude_vm:bal-a-t9-w10') || 0
    const t7Conc = concCounts.get('claude_vm:bal-t7-w100') || 0
    assert.equal(t7Conc, 0, `balanced concurrent must keep all 8 on Tier 9 (got t7=${t7Conc})`)
    assert.ok(
      w30Conc >= 5 && w30Conc <= 7 && w10Conc >= 1 && w10Conc <= 3,
      `balanced conc 3:1 expected ~6:2, got ${w30Conc}:${w10Conc}`,
    )

    // Fill remaining 8 Tier-9 seats (total 16), then #17 must spill to Tier 7 (proves Tier 7 is eligible!)
    for (let i = 8; i < 16; i += 1) {
      const r = await daemon.acquire(
        makeAcquireReq({
          poolId: '__virtual_claude__',
          model: 'claude-sonnet-4-6',
          modelFamily: 'claude',
          protocol: 'anthropic',
          sessionId: `s2-bal-conc-${i}`,
          configVersion: vBal,
          epoch: 'ep_s2',
        }),
      )
      heldBal.push(r.lease_id)
      assert.notEqual(r.selected_node.node_id, 'bal-t7-w100', `pick #${i + 1} must still land on Tier 9`)
    }
    const spillT7 = await daemon.acquire(
      makeAcquireReq({
        poolId: '__virtual_claude__',
        model: 'claude-sonnet-4-6',
        modelFamily: 'claude',
        protocol: 'anthropic',
        sessionId: 's2-bal-spill-17',
        configVersion: vBal,
        epoch: 'ep_s2',
      }),
    )
    assert.equal(spillT7.selected_node.node_id, 'bal-t7-w100', 'pick #17 must spill to Tier 7 once Tier 9 is full')
    heldBal.push(spillT7.lease_id)
    for (const lid of heldBal) await daemon.release(lid)

    checks.push({
      id: 'S2.1',
      name: 'balanced: strict priority + 3:1 weight ratio (serial & concurrent, no L2 hijack, T7 spill on #17)',
      ok: true,
      detail: `serial=${w30Serial}:${w10Serial} (t7=${t7Serial}), conc8=${w30Conc}:${w10Conc} (t7=${t7Conc}), spill#17=${spillT7.selected_node.node_id}`,
    })

    // 2.2 `fill`: packs weight-30 node (member_order=2!) completely (4/4) before weight-10 (member_order=1), spills T7 on #9!
    const fillNodes = buildStrategyNodes('fill', 'claude_vm', 'anthropic', null, 4)
    const vFill = await syncStrategyPool({
      poolId: '__virtual_claude__',
      mainPool: 'anthropic',
      providerScope: 'anthropic',
      strategy: 'fill',
      nodes: fillNodes,
    })
    const fillSeq = []
    const heldFill = []
    for (let i = 0; i < 9; i += 1) {
      const r = await daemon.acquire(
        makeAcquireReq({
          poolId: '__virtual_claude__',
          model: 'claude-sonnet-4-6',
          modelFamily: 'claude',
          protocol: 'anthropic',
          sessionId: `s2-fill-${i}`,
          configVersion: vFill,
          epoch: 'ep_s2',
        }),
      )
      heldFill.push(r.lease_id)
      fillSeq.push(r.selected_node.node_id)
    }
    for (const lid of heldFill) await daemon.release(lid)
    assert.deepEqual(
      fillSeq.slice(0, 4),
      ['fill-z-t9-w30', 'fill-z-t9-w30', 'fill-z-t9-w30', 'fill-z-t9-w30'],
      `fill picks 1..4 must pack higher-weight node full first despite member_order=2, got ${JSON.stringify(fillSeq)}`,
    )
    assert.deepEqual(
      fillSeq.slice(4, 8),
      ['fill-a-t9-w10', 'fill-a-t9-w10', 'fill-a-t9-w10', 'fill-a-t9-w10'],
      `fill picks 5..8 must fill remaining Tier-9 node, got ${JSON.stringify(fillSeq)}`,
    )
    assert.equal(fillSeq[8], 'fill-t7-w100', 'pick 9 must spill to Tier 7 only after Tier 9 is full')

    checks.push({
      id: 'S2.2',
      name: 'fill: packs weight-30 (order=2) full before weight-10 (order=1), spills Tier 7 only on #9',
      ok: true,
      detail: `sequence=[${fillSeq.join(', ')}]`,
    })

    // 2.3 `cache_first`: intra-tier L2 warm hit + intra-tier idle_first, zero cross-tier priority inversion!
    const cfNodes = buildStrategyNodes('cf', 'claude_vm', 'anthropic', null, 2)
    const vCf = await syncStrategyPool({
      poolId: '__virtual_claude__',
      mainPool: 'anthropic',
      providerScope: 'anthropic',
      strategy: 'cache_first',
      nodes: cfNodes,
    })
    // Seed L2 machine home on Tier 9 w10 (explicitly excluding w30 on turn 1)
    const cfSeed = await daemon.acquire(
      makeAcquireReq({
        poolId: '__virtual_claude__',
        model: 'claude-sonnet-4-6',
        modelFamily: 'claude',
        protocol: 'anthropic',
        sessionId: 's2-cf-seed-t9',
        machineId: 'machine-hot-t9',
        configVersion: vCf,
        epoch: 'ep_s2',
        extra: { exclude_nodes: ['claude_vm:cf-z-t9-w30'] },
      }),
    )
    assert.equal(cfSeed.selected_node.node_id, 'cf-a-t9-w10')
    await daemon.commit(cfSeed.lease_id)
    await daemon.release(cfSeed.lease_id)

    // New session on same machine-hot-t9 MUST reuse cf-a-t9-w10 (intra-tier cache hit!)
    const cfHit = await daemon.acquire(
      makeAcquireReq({
        poolId: '__virtual_claude__',
        model: 'claude-sonnet-4-6',
        modelFamily: 'claude',
        protocol: 'anthropic',
        sessionId: 's2-cf-hit-t9',
        machineId: 'machine-hot-t9',
        configVersion: vCf,
        epoch: 'ep_s2',
      }),
    )
    assert.equal(cfHit.selected_node.node_id, 'cf-a-t9-w10', 'cache_first must hit intra-tier L2 warm node')
    await daemon.release(cfHit.lease_id)

    // Unbound new session while cf-a-t9-w10 has foreign session and cf-z-t9-w30 + cf-t7-w100 are idle -> picks Tier-9 idle!
    const cfUnbound = await daemon.acquire(
      makeAcquireReq({
        poolId: '__virtual_claude__',
        model: 'claude-sonnet-4-6',
        modelFamily: 'claude',
        protocol: 'anthropic',
        sessionId: 's2-cf-unbound-idle',
        configVersion: vCf,
        epoch: 'ep_s2',
      }),
    )
    assert.equal(
      cfUnbound.selected_node.node_id,
      'cf-z-t9-w30',
      'cache_first unbound request must pick intra-tier idle Tier-9 node, never Tier 7',
    )
    await daemon.commit(cfUnbound.lease_id)
    await daemon.release(cfUnbound.lease_id)

    // Seed L2 machine home on Tier 7 (while Tier 9 is excluded), then release exclusion:
    // next new session on machine-low-t7 MUST pick Tier 9, NEVER invert to Tier 7!
    const cfLowSeed = await daemon.acquire(
      makeAcquireReq({
        poolId: '__virtual_claude__',
        model: 'claude-sonnet-4-6',
        modelFamily: 'claude',
        protocol: 'anthropic',
        sessionId: 's2-cf-seed-t7',
        machineId: 'machine-low-t7',
        configVersion: vCf,
        epoch: 'ep_s2',
        extra: { exclude_nodes: ['claude_vm:cf-z-t9-w30', 'claude_vm:cf-a-t9-w10'] },
      }),
    )
    assert.equal(cfLowSeed.selected_node.node_id, 'cf-t7-w100')
    await daemon.commit(cfLowSeed.lease_id)
    await daemon.release(cfLowSeed.lease_id)

    const cfNoInvert = await daemon.acquire(
      makeAcquireReq({
        poolId: '__virtual_claude__',
        model: 'claude-sonnet-4-6',
        modelFamily: 'claude',
        protocol: 'anthropic',
        sessionId: 's2-cf-no-invert',
        machineId: 'machine-low-t7',
        configVersion: vCf,
        epoch: 'ep_s2',
      }),
    )
    assert.notEqual(
      cfNoInvert.selected_node.node_id,
      'cf-t7-w100',
      'cache_first MUST NEVER drop from Tier 9 to Tier 7 for L2 affinity or idle_first',
    )
    await daemon.release(cfNoInvert.lease_id)

    checks.push({
      id: 'S2.3',
      name: 'cache_first: intra-tier L2 warm hit & idle_first without cross-tier priority inversion',
      ok: true,
      detail: `same-tier hit=${cfHit.selected_node.node_id}; intra-tier idle=${cfUnbound.selected_node.node_id}; lower-tier stick promoted to ${cfNoInvert.selected_node.node_id}`,
    })

    // 2.4 Independent strategies across all 3 main pools simultaneously (Anthropic=balanced, OpenAI=fill, Google=cache_first)
    ver += 1
    const multiAnt = buildStrategyNodes('ma', 'claude_vm', 'anthropic', null, 4)
    const multiOai = buildStrategyNodes('mo', 'codex_vm', 'openai', 'openai', 4)
    const multiGoo = buildStrategyNodes('mg', 'gemini_env', 'google', 'google.gemini', 4)
    await daemon.syncConfig({
      config_version: ver,
      config_snapshot: {
        config_version: ver,
        pools: [
          makePool({
            id: '__virtual_claude__',
            mainPool: 'anthropic',
            providerScope: 'anthropic',
            strategy: 'balanced',
            members: multiAnt.map((n, i) => makeMember(n, i + 1)),
          }),
          makePool({
            id: '__virtual_codex__',
            mainPool: 'openai',
            providerScope: 'openai',
            strategy: 'fill',
            members: multiOai.map((n, i) => makeMember(n, i + 1)),
          }),
          makePool({
            id: '__virtual_gemini__',
            mainPool: 'google',
            providerScope: 'google',
            strategy: 'cache_first',
            members: multiGoo.map((n, i) => makeMember(n, i + 1)),
          }),
        ],
        nodes: [...multiAnt, ...multiOai, ...multiGoo],
      },
    })
    const liveMulti = await daemon.live()
    assert.equal(liveMulti.main_pools.anthropic.strategy, 'balanced')
    assert.equal(liveMulti.main_pools.openai.strategy, 'fill')
    assert.equal(liveMulti.main_pools.google.strategy, 'cache_first')

    // OpenAI fill check: 2 concurrent must both pack mo-z-t9-w30 despite member_order=2
    const o1 = await daemon.acquire(
      makeAcquireReq({
        poolId: '__virtual_codex__',
        model: 'gpt-5.4',
        modelFamily: 'openai',
        protocol: 'openai',
        sessionId: 's2-o1',
        configVersion: ver,
        epoch: 'ep_s2',
      }),
    )
    const o2 = await daemon.acquire(
      makeAcquireReq({
        poolId: '__virtual_codex__',
        model: 'gpt-5.4',
        modelFamily: 'openai',
        protocol: 'openai',
        sessionId: 's2-o2',
        configVersion: ver,
        epoch: 'ep_s2',
      }),
    )
    assert.equal(o1.selected_node.node_id, 'mo-z-t9-w30')
    assert.equal(o2.selected_node.node_id, 'mo-z-t9-w30')
    await daemon.release(o1.lease_id)
    await daemon.release(o2.lease_id)

    // Google cache_first check: intra-tier L2 hit on mg-a-t9-w10
    const gSeed = await daemon.acquire(
      makeAcquireReq({
        poolId: '__virtual_gemini__',
        model: 'gemini-2.5-pro',
        modelFamily: 'gemini',
        protocol: 'google.gemini',
        sessionId: 's2-g-seed',
        machineId: 'g-mach-hot',
        configVersion: ver,
        epoch: 'ep_s2',
        extra: { exclude_nodes: ['gemini_env:mg-z-t9-w30'] },
      }),
    )
    assert.equal(gSeed.selected_node.node_id, 'mg-a-t9-w10')
    await daemon.commit(gSeed.lease_id)
    await daemon.release(gSeed.lease_id)

    const gHit = await daemon.acquire(
      makeAcquireReq({
        poolId: '__virtual_gemini__',
        model: 'gemini-2.5-pro',
        modelFamily: 'gemini',
        protocol: 'google.gemini',
        sessionId: 's2-g-hit',
        machineId: 'g-mach-hot',
        configVersion: ver,
        epoch: 'ep_s2',
      }),
    )
    assert.equal(gHit.selected_node.node_id, 'mg-a-t9-w10', 'Google cache_first must hit intra-tier L2 warm node')
    await daemon.release(gHit.lease_id)

    checks.push({
      id: 'S2.4',
      name: '3-pool simultaneous independent strategies (anthropic=balanced, openai=fill, google=cache_first)',
      ok: true,
      detail: 'all 3 main_pools reported & actively enforced independent Web strategies',
    })
    return { stage: 2, title: 'Strict Priority Tiers + Weight + Web Strategies', ok: true, checks }
  } finally {
    await daemon.stop()
  }
}

/**
 * Stage 3: Atomic Pre-Admission Queue, 12,000 Preloaded Sticky Bindings & Burst Concurrency.
 */
async function runStage3AtomicQueueAndBurst({ binPath, sandboxRoot, maxDecideP99Us = 2_000 }) {
  const checks = []
  const latencies = {}
  const daemon = await startIsolatedDaemon({
    binPath,
    workDir: path.join(sandboxRoot, 'stage3'),
    maxSockets: 512,
  })
  try {
    // 3.1 Preload 12,000 live sticky bindings + 10 nodes (64 conc each) -> 500 concurrent requests
    const nowMs = Date.now()
    const scaleNodes = Array.from({ length: 10 }, (_, i) =>
      makeNode({
        nodeType: 'claude_vm',
        id: `scale-${i + 1}`,
        provider: 'anthropic',
        tier: 8,
        subWeight: 10,
        maxConc: 64,
        maxSess: 64,
      }),
    )
    const stickyBindings = []
    for (let i = 0; i < 6_000; i += 1) {
      const node = scaleNodes[i % scaleNodes.length]
      stickyBindings.push({
        scope_kind: 'session',
        pool_id: '__virtual_claude__',
        model_family: 'claude',
        identity_id: `preloaded-sess-${i}`,
        node_key: node.node_key,
        node_type: node.node_type,
        node_id: node.node_id,
        bound_at_ms: nowMs - 10_000,
        last_seen_ms: nowMs - 5_000,
        expires_at_ms: nowMs + 86_400_000,
        hits: 1,
        generation: 1,
      })
      stickyBindings.push({
        scope_kind: 'machine',
        pool_id: '__virtual_claude__',
        model_family: 'claude',
        identity_id: `preloaded-mach-${i}`,
        node_key: node.node_key,
        node_type: node.node_type,
        node_id: node.node_id,
        machine_id: `preloaded-mach-${i}`,
        bound_at_ms: nowMs - 10_000,
        last_seen_ms: nowMs - 5_000,
        expires_at_ms: nowMs + 604_800_000,
        hits: 1,
        generation: 1,
      })
    }

    const boot = await daemon.bootstrap({
      controller_epoch: 'ep_s3',
      role: 'leader',
      config_version: 1,
      config_snapshot: {
        config_version: 1,
        pools: [
          makePool({
            id: '__virtual_claude__',
            mainPool: 'anthropic',
            providerScope: 'anthropic',
            strategy: 'cache_first',
            members: scaleNodes.map((n, i) => makeMember(n, i + 1)),
          }),
        ],
        nodes: scaleNodes,
      },
      active_sticky_bindings: stickyBindings,
    })
    assert.equal(boot.sticky_loaded, 12_000, `expected 12,000 preloaded stickies, got ${boot.sticky_loaded}`)

    const decideSamples = []
    const rttSamples = []
    const totalReqs = 500
    const workers = 16
    let cursor = 0
    await Promise.all(
      Array.from({ length: workers }, async () => {
        for (;;) {
          const idx = cursor
          cursor += 1
          if (idx >= totalReqs) break
          const acq = await daemon.acquire(
            makeAcquireReq({
              poolId: '__virtual_claude__',
              model: 'claude-sonnet-4-6',
              modelFamily: 'claude',
              protocol: 'anthropic',
              sessionId: `s3-scale-sess-${idx}`,
              machineId: `s3-scale-mach-${idx % 50}`,
              configVersion: 1,
              epoch: 'ep_s3',
            }),
          )
          decideSamples.push(Number(acq.explain?.decide_us || 0))
          rttSamples.push(acq._rttUs)
          await daemon.commit(acq.lease_id)
          await daemon.release(acq.lease_id)
        }
      }),
    )
    const hScale = await daemon.health()
    assert.equal(hScale.active_leases, 0, 'zero ghost leases after 500-req 12k-sticky burst')
    assert.equal(hScale.active_session_gates, 0, 'zero leaked session gates after 500-req burst')
    latencies.scale12kDecideUs = computeStats(decideSamples)
    latencies.scale12kUdsRttUs = computeStats(rttSamples)
    assert.ok(
      latencies.scale12kDecideUs.p99 < maxDecideP99Us,
      `12k-sticky Rust decide_us P99 must be < ${maxDecideP99Us}us (O(1) hot path), got ${latencies.scale12kDecideUs.p99}us`,
    )

    checks.push({
      id: 'S3.1',
      name: '12,000 sticky bindings + 500-req burst O(1) latency & 0 ghost leases',
      ok: true,
      detail: `decide_us p50=${latencies.scale12kDecideUs.p50}us p99=${latencies.scale12kDecideUs.p99}us | UDS p50=${latencies.scale12kUdsRttUs.p50}us p99=${latencies.scale12kUdsRttUs.p99}us`,
    })

    // 3.2 Saturated 200-burst onto 10 seats (5 nodes x 2 conc, queue_max=150) + cancels + dynamic 429
    const burstNodes = Array.from({ length: 5 }, (_, i) =>
      makeNode({
        nodeType: 'claude_vm',
        id: `burst-${i + 1}`,
        provider: 'anthropic',
        tier: 8,
        subWeight: 10,
        maxConc: 2,
        maxSess: 2,
      }),
    )
    await daemon.syncConfig({
      config_version: 2,
      config_snapshot: {
        config_version: 2,
        pools: [
          makePool({
            id: '__virtual_claude__',
            mainPool: 'anthropic',
            providerScope: 'anthropic',
            strategy: 'balanced',
            members: burstNodes.map((n, i) => makeMember(n, i + 1)),
            extra: { queue_max: 150, queue_wait_ms: 10_000 },
          }),
        ],
        nodes: burstNodes,
      },
    })

    let okCount = 0
    let queueFullCount = 0
    let abortedCount = 0
    let otherErrCount = 0
    let injected429Once = false
    const fastRejectUs = []
    const controllers = []

    const tasks = Array.from({ length: 200 }, (_, i) => {
      const ac = new AbortController()
      controllers.push({ idx: i, ac })
      return (async () => {
        try {
          const acq = await daemon.acquire(
            makeAcquireReq({
              poolId: '__virtual_claude__',
              model: 'claude-sonnet-4-6',
              modelFamily: 'claude',
              protocol: 'anthropic',
              sessionId: `s3-burst-${i}`,
              configVersion: 2,
              epoch: 'ep_s3',
            }),
            { signal: ac.signal, timeoutMs: 14_000 },
          )
          await sleep(35)
          if (!injected429Once && acq.selected_node.node_id === 'burst-1') {
            injected429Once = true
            await daemon.release({
              lease_id: acq.lease_id,
              outcome: 'error',
              http_status: 429,
              error_class: 'rate_limit429',
              retry_after_sec: 15,
            })
          } else {
            await daemon.release(acq.lease_id)
          }
          okCount += 1
        } catch (err) {
          if (err.name === 'AbortError') {
            abortedCount += 1
          } else if (err.status === 429 && err.code === 'pool_queue_full') {
            queueFullCount += 1
            if (Number.isFinite(err.rttUs)) fastRejectUs.push(err.rttUs)
          } else {
            otherErrCount += 1
          }
        }
      })()
    })

    // Abort 15 queued waiters mid-burst to verify RAII ticket cleanup + relay-on-drop
    await sleep(25)
    for (const { idx, ac } of controllers) {
      if (idx >= 50 && idx < 65) ac.abort()
    }

    await Promise.all(tasks)
    await sleep(60)
    const hBurst = await daemon.health()
    const liveBurst = await daemon.live()
    assert.equal(otherErrCount, 0, `unexpected errors during 200-burst: ${otherErrCount}`)
    assert.ok(queueFullCount >= 1, `expected queue_max=150 overflow 429 rejects, got ${queueFullCount}`)
    assert.ok(okCount >= 120, `expected >=120 completed requests, got ${okCount}`)
    assert.equal(hBurst.active_leases, 0, 'zero ghost leases after saturated burst + aborts')
    assert.equal(liveBurst.global_queue_depth, 0, 'zero stuck global queue entries after saturated burst')
    assert.equal(liveBurst.main_pools.anthropic.queue_depth, 0, 'zero stuck anthropic pool queue entries')
    latencies.queueFullRejectRttUs = computeStats(fastRejectUs)

    checks.push({
      id: 'S3.2',
      name: 'Saturated 200-burst on 10 seats (maxSockets=512) + aborts + 429 + fast-reject 429',
      ok: true,
      detail: `ok=${okCount} queue_full_429=${queueFullCount} aborted=${abortedCount} fast429_p99=${latencies.queueFullRejectRttUs.p99}us leases=0 queue=0`,
    })

    // 3.3 `Continuing > Normal` + Normal FIFO order + live gate re-check on wake + queue timeout cleanup
    const singleNode = [
      makeNode({
        nodeType: 'claude_vm',
        id: 'q-only',
        provider: 'anthropic',
        tier: 8,
        subWeight: 10,
        maxConc: 1,
        maxSess: 8,
      }),
    ]
    await daemon.syncConfig({
      config_version: 3,
      config_snapshot: {
        config_version: 3,
        pools: [
          makePool({
            id: '__virtual_claude__',
            mainPool: 'anthropic',
            providerScope: 'anthropic',
            strategy: 'balanced',
            members: [makeMember(singleNode[0], 1)],
            extra: { queue_max: 8, queue_wait_ms: 2_000 },
          }),
        ],
        nodes: singleNode,
      },
    })

    // Pin s3-cont-sess to q-only
    const pinCont = await daemon.acquire(
      makeAcquireReq({
        poolId: '__virtual_claude__',
        model: 'claude-sonnet-4-6',
        modelFamily: 'claude',
        protocol: 'anthropic',
        sessionId: 's3-cont-sess',
        configVersion: 3,
        epoch: 'ep_s3',
      }),
    )
    await daemon.commit(pinCont.lease_id)
    await daemon.release(pinCont.lease_id)

    // Hold the 1 seat, enqueue norm-1 -> norm-2 -> continuing, verify wake order = [continuing, norm-1, norm-2]
    const holder = await daemon.acquire(
      makeAcquireReq({
        poolId: '__virtual_claude__',
        model: 'claude-sonnet-4-6',
        modelFamily: 'claude',
        protocol: 'anthropic',
        sessionId: 's3-holder',
        configVersion: 3,
        epoch: 'ep_s3',
      }),
    )
    const wakeOrder = []
    const norm1P = daemon
      .acquire(
        makeAcquireReq({
          poolId: '__virtual_claude__',
          model: 'claude-sonnet-4-6',
          modelFamily: 'claude',
          protocol: 'anthropic',
          sessionId: 's3-norm-1',
          configVersion: 3,
          epoch: 'ep_s3',
        }),
      )
      .then(async (r) => {
        wakeOrder.push('norm-1')
        await sleep(15)
        await daemon.release(r.lease_id)
      })
    await sleep(30)
    const norm2P = daemon
      .acquire(
        makeAcquireReq({
          poolId: '__virtual_claude__',
          model: 'claude-sonnet-4-6',
          modelFamily: 'claude',
          protocol: 'anthropic',
          sessionId: 's3-norm-2',
          configVersion: 3,
          epoch: 'ep_s3',
        }),
      )
      .then(async (r) => {
        wakeOrder.push('norm-2')
        await sleep(15)
        await daemon.release(r.lease_id)
      })
    await sleep(30)
    const contP = daemon
      .acquire(
        makeAcquireReq({
          poolId: '__virtual_claude__',
          model: 'claude-sonnet-4-6',
          modelFamily: 'claude',
          protocol: 'anthropic',
          sessionId: 's3-cont-sess',
          configVersion: 3,
          epoch: 'ep_s3',
        }),
      )
      .then(async (r) => {
        wakeOrder.push('continuing')
        await sleep(15)
        await daemon.release(r.lease_id)
      })
    await sleep(30)
    await daemon.release(holder.lease_id)
    await Promise.all([norm1P, norm2P, contP])
    assert.deepEqual(
      wakeOrder,
      ['continuing', 'norm-1', 'norm-2'],
      `Continuing ticket must jump ahead of Normal FIFO waiters, got ${JSON.stringify(wakeOrder)}`,
    )

    // Live gate re-check on wake: block new sessions while new-session waiter is queued + verify clean timeout
    await daemon.syncConfig({
      config_version: 4,
      config_snapshot: {
        config_version: 4,
        pools: [
          makePool({
            id: '__virtual_claude__',
            mainPool: 'anthropic',
            providerScope: 'anthropic',
            strategy: 'balanced',
            members: [makeMember(singleNode[0], 1)],
            extra: { queue_max: 8, queue_wait_ms: 350 },
          }),
        ],
        nodes: singleNode,
      },
    })
    const holder2 = await daemon.acquire(
      makeAcquireReq({
        poolId: '__virtual_claude__',
        model: 'claude-sonnet-4-6',
        modelFamily: 'claude',
        protocol: 'anthropic',
        sessionId: 's3-holder-2',
        configVersion: 4,
        epoch: 'ep_s3',
      }),
    )
    const blockedWaitP = daemon
      .acquire(
        makeAcquireReq({
          poolId: '__virtual_claude__',
          model: 'claude-sonnet-4-6',
          modelFamily: 'claude',
          protocol: 'anthropic',
          sessionId: 's3-new-blocked',
          configVersion: 4,
          epoch: 'ep_s3',
        }),
      )
      .then(
        () => ({ ok: true }),
        (err) => ({ ok: false, status: err.status, code: err.code, retryAfterSec: err.retryAfterSec }),
      )
    await sleep(30)
    await daemon.telemetry([{ node_key: 'claude_vm:q-only', new_sessions_blocked: true }])
    await daemon.release(holder2.lease_id)
    const blockedRes = await blockedWaitP
    assert.equal(blockedRes.ok, false, 'queued new session MUST NOT wake onto node that turned new_sessions_blocked')

    const hAfter = await daemon.health()
    const liveAfter = await daemon.live()
    assert.equal(hAfter.active_leases, 0, 'zero leaked leases after queue wake re-check')
    assert.equal(liveAfter.global_queue_depth, 0, 'zero leaked queue slots after queue timeout/re-check')

    checks.push({
      id: 'S3.3',
      name: 'Continuing > Normal FIFO priority + live gate re-check on wake + clean queue timeout',
      ok: true,
      detail: `wakeOrder=[${wakeOrder.join(',')}]; blockedNewWaiter=${blockedRes.code}; leases=0 queue=0`,
    })
    return { stage: 3, title: 'Atomic Pre-Admission Queue & Burst Concurrency', ok: true, checks, latencies }
  } finally {
    await daemon.stop()
  }
}

/**
 * Stage 4: Node Control-Plane <-> Rust IPC + Golden `/internal/v1/live` & Two-State API Projection Parity.
 */
async function runStage4NodeProjectionParity({ binPath, sandboxRoot, outGolden }) {
  const checks = []
  const workDir = path.join(sandboxRoot, 'stage4')
  fs.mkdirSync(workDir, { recursive: true })
  const { createDatabase } = await import('../src/lib/db/database.mjs')
  const { createSchedulerRuntime } = await import('../src/lib/scheduler/scheduler-runtime.mjs')
  const { resolveSlotState } = await import('../src/lib/pool/schedule-state.mjs')

  const db = createDatabase({ dbPath: path.join(workDir, 'kin.db') })
  const futureSec = Math.floor(Date.now() / 1000) + 7_200
  const state = {
    vms: [
      {
        id: 'vm-claude-1',
        name: 'Claude 1',
        kind: 'claude',
        status: 'running',
        schedulable: true,
        proxy_cli_enabled: true,
        proxy: { id: 'px-1', host: '127.0.0.1', port: 1080 },
        policy: { priority: 9, weight: 30, max_concurrency: 4, session_slots: 4 },
        claude: {
          account_uuid: 'acc-c1',
          account_tier: 'max',
          account_tier_source: 'profile',
          has_access: true,
          has_refresh: true,
          expires_at: futureSec * 1000,
        },
      },
      {
        id: 'vm-claude-2',
        name: 'Claude 2',
        kind: 'claude',
        status: 'running',
        schedulable: true,
        proxy_cli_enabled: true,
        proxy: { id: 'px-2', host: '127.0.0.1', port: 1081 },
        policy: { priority: 9, max_concurrency: 4, session_slots: 4 },
        claude: {
          account_uuid: 'acc-c2',
          account_tier: 'pro',
          account_tier_source: 'profile',
          has_access: true,
          has_refresh: true,
          expires_at: futureSec * 1000,
        },
      },
      {
        id: 'vm-codex-1',
        name: 'Codex 1',
        kind: 'codex',
        status: 'running',
        schedulable: true,
        policy: { priority: 8, max_concurrency: 4, session_slots: 4 },
        codex: { plan_type: 'plus' },
      },
    ],
    geminiEnvs: [
      {
        id: 'gem-1',
        name: 'Gemini 1',
        enabled: true,
        healthy: true,
        schedulable: true,
        priority: 8,
        max_concurrency: 6,
        max_sessions: 6,
        models: ['gemini-2.5-pro'],
      },
    ],
    routing: {
      pool: { strategy: 'cache_first', fallback_wait_timeout_ms: 120_000 },
      codex: { pool: { strategy: 'fill' }, quota: { limit_5h: 0.9, limit_7d: 0.95 } },
      gemini: { pool: { strategy: 'round_robin', max_concurrency_per_account: 6, max_sessions_per_account: 6 } },
    },
  }

  const runtime = createSchedulerRuntime({
    getDb: () => db,
    getVms: () => state.vms,
    getRoutingConfig: () => state.routing,
    apiKeyStore: {
      db,
      getById: () => null,
      authenticate: () => ({ ok: false }),
      reload: () => {},
    },
    apiEndpointStore: { listRaw: () => [] },
    geminiScheduler: { listEnvironments: () => state.geminiEnvs },
    telemetryIntervalMs: 0,
    clientOptions: {
      binPath,
      dataDir: workDir,
      socketPath: process.platform === 'win32' ? undefined : path.join(workDir, 'rt.sock'),
      tokenPath: path.join(workDir, 'rt.token'),
      capFile: path.join(workDir, 'rt.cap.json'),
    },
  })

  try {
    await runtime.start({ waitMs: 6_000, startLoops: false })
    const snap = runtime.buildConfigSnapshot()
    const claudePool = snap.pools.find((p) => p.id === '__virtual_claude__')
    const codexPool = snap.pools.find((p) => p.id === '__virtual_codex__')
    const geminiPool = snap.pools.find((p) => p.id === '__virtual_gemini__')

    assert.equal(
      claudePool?.intra_tier_strategy,
      'cache_first',
      'Anthropic cache_first must survive buildConfigSnapshot',
    )
    assert.equal(
      codexPool?.intra_tier_strategy,
      'fill',
      'OpenAI independent strategy fill must survive buildConfigSnapshot',
    )
    assert.equal(
      geminiPool?.intra_tier_strategy,
      'balanced',
      `Google legacy round_robin must normalize to balanced, got ${geminiPool?.intra_tier_strategy}`,
    )
    assert.equal(
      claudePool?.queue_wait_ms,
      120_000,
      `queue_wait_ms must NOT be clamped to 60s (expected 120000, got ${claudePool?.queue_wait_ms})`,
    )

    // Default weight=10 parity across all 3 pools + explicit weight=30 pass-through
    const nC1 = snap.nodes.find((n) => n.node_key === 'claude_vm:vm-claude-1')
    const nC2 = snap.nodes.find((n) => n.node_key === 'claude_vm:vm-claude-2')
    const nO1 = snap.nodes.find((n) => n.node_key === 'codex_vm:vm-codex-1')
    const nG1 = snap.nodes.find((n) => n.node_key === 'gemini_env:gem-1')
    assert.equal(nC1?.sub_weight, 30, 'explicit Claude weight=30 must pass through')
    assert.equal(nC2?.sub_weight, 10, 'unset Claude weight must default to 10')
    assert.equal(nO1?.sub_weight, 10, 'unset Codex weight must default to 10')
    assert.ok(nG1, 'Gemini env node must be compiled into config snapshot')
    assert.equal(nG1.sub_weight, 10, 'unset Gemini weight must default to 10')

    await runtime.syncConfigNow('replay-stage4')
    const live = await runtime.fetchLiveSnapshot({ force: true, allowStale: false })
    assert.ok(live?.main_pools, 'runtime liveSnapshot must expose Rust main_pools')
    assertTwoStatePoolSummary(live.main_pools.anthropic, 'S4/anthropic')
    assertTwoStatePoolSummary(live.main_pools.openai, 'S4/openai')
    assertTwoStatePoolSummary(live.main_pools.google, 'S4/google')
    assert.equal(live.main_pools.anthropic.strategy, 'cache_first')
    assert.equal(live.main_pools.openai.strategy, 'fill')
    assert.equal(live.main_pools.google.strategy, 'balanced')

    checks.push({
      id: 'S4.1',
      name: 'Node buildConfigSnapshot -> Rust /live strategy, >60s timeout & weight=10 parity across 3 pools',
      ok: true,
      detail: `anthropic=${live.main_pools.anthropic.strategy}, openai=${live.main_pools.openai.strategy}, google=${live.main_pools.google.strategy}, queue_wait_ms=${claudePool.queue_wait_ms}`,
    })

    // Verify Node resolveSlotState 2-state projection for restricted vs unavailable vs off
    const slotRestricted = resolveSlotState({
      vm: state.vms[0],
      availability: { key: 'quota', reason: 'quota_5h_header' },
    })
    const slotUnavailable = resolveSlotState({
      vm: { ...state.vms[0], unschedulable: { reason: 'oauth_revoked' } },
    })
    const slotOff = resolveSlotState({
      vm: { ...state.vms[0], schedule_off: true },
    })
    assert.equal(slotRestricted.availability_state, 'available', 'quota-restricted slot must project as available')
    assert.equal(slotRestricted.restricted, true, 'quota-restricted slot must set restricted=true')
    assert.equal(slotUnavailable.availability_state, 'unavailable', 'oauth_revoked slot must project as unavailable')
    assert.equal(slotUnavailable.restricted, false, 'unavailable slot must set restricted=false')
    assert.equal(slotOff.availability_state, 'unavailable', 'schedule_off slot must project as unavailable')
    assert.equal(slotOff.restricted, false, 'schedule_off slot must set restricted=false')

    checks.push({
      id: 'S4.2',
      name: 'Node resolveSlotState 2-state projection (restricted inside available vs unavailable/off)',
      ok: true,
      detail: `restricted={state:${slotRestricted.availability_state},restricted:${slotRestricted.restricted}} unavailable={state:${slotUnavailable.availability_state}} off={state:${slotOff.availability_state}}`,
    })

    const golden = {
      generated_at: new Date().toISOString(),
      main_pools: live.main_pools,
      slot_projections: {
        restricted: slotRestricted,
        unavailable: slotUnavailable,
        off: slotOff,
      },
    }
    if (outGolden) {
      const safeOut = assertSafeReplayPath(outGolden, { label: 'out-golden' })
      fs.mkdirSync(path.dirname(safeOut), { recursive: true })
      fs.writeFileSync(safeOut, `${JSON.stringify(golden, null, 2)}\n`, 'utf8')
    }
    return { stage: 4, title: 'Node Control-Plane IPC & Golden 2-State Projection', ok: true, checks, golden }
  } finally {
    await runtime.shutdown({ drain: false, stopProcess: true })
    db.close()
  }
}

export async function runReplaySuite(opts = {}) {
  const stages = opts.stages || new Set(['0', '1', '2', '3', '4'])
  const results = []
  let sandboxRoot = null
  try {
    if (stages.has('0') || opts.checkGuard) {
      results.push(await runStage0GuardSelfCheck())
      if (opts.checkGuard) return { ok: true, results }
    }

    const binPath = resolveSchedulerBin(opts.bin)
    sandboxRoot = opts.workDir
      ? assertSafeReplayPath(opts.workDir, { label: 'work-dir' })
      : fs.mkdtempSync(path.join(os.tmpdir(), 'kin-replay-sched-'))

    if (stages.has('1')) results.push(await runStage1ThreePoolTwoState({ binPath, sandboxRoot }))
    if (stages.has('2')) results.push(await runStage2PriorityWeightStrategies({ binPath, sandboxRoot }))
    if (stages.has('3')) {
      results.push(
        await runStage3AtomicQueueAndBurst({
          binPath,
          sandboxRoot,
          maxDecideP99Us: opts.maxDecideP99Us ?? 2_000,
        }),
      )
    }
    if (stages.has('4')) {
      results.push(await runStage4NodeProjectionParity({ binPath, sandboxRoot, outGolden: opts.outGolden }))
    }
    return { ok: results.every((r) => r.ok), binPath, results }
  } finally {
    if (sandboxRoot && !opts.keepTmp && !opts.workDir) {
      fs.rmSync(sandboxRoot, { recursive: true, force: true })
    }
  }
}

function printHumanReport(summary) {
  console.log(`\n=== vm2api Local Scheduler Replay (${summary.ok ? 'PASS' : 'FAIL'}) ===`)
  if (summary.binPath) console.log(`binary: ${summary.binPath}`)
  for (const st of summary.results) {
    console.log(`\n[Stage ${st.stage}] ${st.title} — ${st.ok ? 'PASS' : 'FAIL'}`)
    for (const c of st.checks || []) {
      console.log(`  ${c.ok ? 'PASS' : 'FAIL'} ${c.id.padEnd(5)} ${c.name} :: ${c.detail}`)
    }
    if (st.latencies) {
      console.log('  Latency table (us):')
      for (const [k, v] of Object.entries(st.latencies)) {
        console.log(`    ${k.padEnd(22)} n=${v.count} p50=${v.p50} p95=${v.p95} p99=${v.p99} max=${v.max}`)
      }
    }
  }
  console.log('')
}

const isMain = process.argv[1] && path.resolve(process.argv[1]) === path.resolve(fileURLToPath(import.meta.url))
if (isMain) {
  const opts = parseArgs(process.argv.slice(2))
  try {
    const summary = await runReplaySuite(opts)
    if (opts.json) {
      console.log(JSON.stringify(summary, null, 2))
    } else {
      printHumanReport(summary)
    }
    process.exit(summary.ok ? 0 : 1)
  } catch (err) {
    console.error(`REPLAY FAIL: ${err?.stack || err?.message || err}`)
    process.exit(1)
  }
}
