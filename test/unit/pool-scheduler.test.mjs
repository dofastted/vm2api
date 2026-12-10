import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import test, { after, before } from 'node:test'
import { fileURLToPath } from 'node:url'
import { ApiKeyStore } from '../../src/lib/admin/api-keys.mjs'
import { SchedulerPoolsRepo } from '../../src/lib/db/repos/scheduler-pools-repo.mjs'
import { openTestDatabase } from '../lib/pg-test-db.mjs'
import {
  FailoverRunner,
  adoptProviderResponseHeaders,
  opaque429Tracker,
  poolOverloadedError,
  vmTimeoutTracker,
} from '../../src/lib/pool/failover-runner.mjs'
import {
  PoolScheduler,
  accountIdOf,
  familyLimitsOf,
  formatPoolSelectionSummary,
  normalizePoolRouting,
  quotaGuardConfigOf,
  quotaGuardLevel,
  seatCapOf,
  validateQuotaRoutingPatch,
} from '../../src/lib/pool/pool-scheduler.mjs'
import {
  SchedulerUnavailableError,
  VIRTUAL_POOL_IDS,
  createSchedulerRuntime,
  formatNodeKey,
} from '../../src/lib/scheduler/scheduler-runtime.mjs'
import { listVms } from '../../src/lib/vm/vm-registry.mjs'
import { shouldGateSchedulerLease } from '../../src/lib/pool/daily-session-gate.mjs'
import { atomicWriteJson, setVmWriteHook } from '../../src/lib/vm/vm-file.mjs'
import {
  flushVmDbSyncAsync,
  resetVmDbSyncState,
  setVmDbSyncPgPool,
  startVmWatch,
  stopVmWatch,
  syncVmFile,
} from '../../src/lib/vm/vm-db-sync.mjs'

const __dirname = path.dirname(fileURLToPath(import.meta.url))
const REPO_ROOT = path.resolve(__dirname, '../..')

function resolveSchedulerBin() {
  for (const candidate of [
    process.env.KIN_SCHEDULER_BIN,
    path.join(REPO_ROOT, 'bin', process.platform === 'win32' ? 'kin-scheduler.exe' : 'kin-scheduler'),
    '/tmp/vm2api-sched-m3-target/release/kin-scheduler',
    '/tmp/vm2api-sched-target/release/kin-scheduler',
  ]) {
    if (candidate && fs.existsSync(candidate)) return candidate
  }
  return null
}

function makeProject(specs = null) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-pool-scheduler-m3-'))
  const vmsDir = path.join(root, 'vms')
  fs.mkdirSync(vmsDir, { recursive: true })
  const list = specs || [
    { id: 'vm-01', accountId: 'account-1', policy: { priority: 5, weight: 10, maxConcurrency: 2 } },
    { id: 'vm-02', accountId: 'account-2', policy: { priority: 5, weight: 10, maxConcurrency: 2 } },
  ]
  for (const spec of list) {
    const vm = {
      id: spec.id,
      name: spec.id,
      platform: 'anthropic',
      status: spec.status ?? 'running',
      schedulable: spec.schedulable ?? true,
      proxy_cli_enabled: true,
      proxy: { id: `proxy-${spec.id}`, url: `socks5h://127.0.0.1:${spec.port || 10001}` },
      runtime: { worker_socket: path.join(vmsDir, spec.id, 'run', 'worker.sock') },
      policy: { maxConcurrency: 2, concurrencyOverride: true, weight: 10, priority: 5, ...(spec.policy || {}) },
      ...(spec.owner_user_id ? { owner_user_id: spec.owner_user_id } : {}),
      claude: {
        account_uuid: spec.accountId || spec.id,
        account_tier: spec.tier || 'max',
        access_token: `access-${spec.accountId || spec.id}`,
        refresh_token: `refresh-${spec.accountId || spec.id}`,
        expires_at: Math.floor(Date.now() / 1000) + 3600,
        ...(spec.claude || {}),
      },
    }
    fs.writeFileSync(path.join(vmsDir, `${spec.id}.json`), JSON.stringify(vm))
  }
  return root
}

class MemoryRuntimeRepo {
  constructor() {
    this.states = new Map()
  }
  get(id) {
    return this.states.get(id) || null
  }
  upsert(state) {
    const next = { ...(this.states.get(state.account_id) || {}), ...state }
    this.states.set(state.account_id, next)
    return next
  }
  markCooldown(id, update) {
    const state = this.states.get(id) || { account_id: id, vm_id: update.vmId, model_states: {} }
    if (update.model) {
      state.model_states = {
        ...(state.model_states || {}),
        [update.model]: { cooldown_until: update.until, reason: update.reason },
      }
    } else {
      state.cooldown_until = update.until
      state.cooldown_reason = update.reason
      state.status = update.status
    }
    this.states.set(id, state)
    return state
  }
  clearExpired() {}
  writeHeartbeat(input) {
    this.upsert(input)
  }
}

let sharedSchedRoot = null
let sharedRuntime = null
let activeRoot = null
let activePoolsRepo = null
let reqSeq = 0

async function syncProjectToRust(root, poolsRepo = null) {
  activeRoot = root
  activePoolsRepo = poolsRepo
  await sharedRuntime.syncConfigNow('pool_scheduler_test')
  await sharedRuntime.pushTelemetryNow()
  if (root && fs.existsSync(root)) {
    for (const vm of listVms(root)) {
      await sharedRuntime.unrestNode(formatNodeKey('claude_vm', vm.id)).catch(() => {})
    }
  }
}

before(async () => {
  const binPath = resolveSchedulerBin()
  assert.ok(binPath, 'kin-scheduler binary must exist for pool-scheduler tests (set KIN_SCHEDULER_BIN)')
  sharedSchedRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'pool-sched-rust-daemon-'))
  sharedRuntime = createSchedulerRuntime({
    cfg: { paths: { data: sharedSchedRoot, project: sharedSchedRoot } },
    getDb: () => activePoolsRepo?.db || null,
    getVms: () => (activeRoot && fs.existsSync(activeRoot) ? listVms(activeRoot) : []),
    getRoutingConfig: () => ({}),
    telemetryIntervalMs: 0,
    clientOptions: {
      binPath,
      socketPath: path.join(sharedSchedRoot, 'run', 'scheduler.sock'),
      tokenPath: path.join(sharedSchedRoot, 'run', 'scheduler.token'),
      capFile: path.join(sharedSchedRoot, 'run', 'scheduler.cap.json'),
      manageProcess: true,
    },
  })
  await sharedRuntime.start({ waitMs: 5_000, startLoops: false })
})

after(async () => {
  if (sharedRuntime) {
    await sharedRuntime.shutdown({ drain: false, stopProcess: true })
    sharedRuntime = null
  }
  if (sharedSchedRoot) {
    fs.rmSync(sharedSchedRoot, { recursive: true, force: true })
    sharedSchedRoot = null
  }
})

// ---------------------------------------------------------------------------
// 1. Pure stateless helper invariants retained after M3 legacy removal
// ---------------------------------------------------------------------------

test('normalizePoolRouting and PoolScheduler.reloadConfig clamp timeouts and report engine=rust', () => {
  const pool = new PoolScheduler({
    config: { sticky_wait_timeout_ms: 500, fallback_wait_timeout_ms: 999999, queue_max: 2000 },
  })
  // sticky_wait_timeout_ms is dead since M3 (Rust spills immediately): stored values pass through unclamped.
  assert.equal(pool.config.sticky_wait_timeout_ms, 500)
  assert.equal(Object.hasOwn(pool.config, 'heartbeat_stale_ms'), false)
  assert.equal(pool.config.fallback_wait_timeout_ms, 300000)
  assert.equal(normalizePoolRouting({ fallback_wait_timeout_ms: 300000 }).fallback_wait_timeout_ms, 300000)
  assert.equal(pool.config.queue_max, 999)
  assert.equal(pool.snapshot().engine, 'rust')
  assert.equal(pool.planner, undefined, 'legacy SeatPlanner must remain removed')
  assert.equal(pool.kernelLeaseStats, undefined, 'legacy KernelLeaseStats must remain removed')

  for (const legacy of ['weighted-round-robin', 'round-robin', 'lru', 'fill-first', 'nope']) {
    assert.equal(normalizePoolRouting({ strategy: legacy }).strategy, 'balanced')
  }
  const deadStored = normalizePoolRouting({
    max_waiters_per_account: 100,
    seat_grace_ms: 999999,
    seat_budget_reserve_pct: 0.9,
    kernel_lease_queue_grace_ms: 999999,
    kernel_lease: 'observe',
  })
  assert.equal(Object.hasOwn(deadStored, 'max_waiters_per_account'), false)
  assert.equal(deadStored.seat_grace_ms, 999999)
  assert.equal(deadStored.seat_budget_reserve_pct, 0.9)
  assert.equal(deadStored.kernel_lease_queue_grace_ms, 999999)
  assert.equal(deadStored.kernel_lease, 'observe')
  for (const deadDefault of [
    'seat_grace_ms',
    'seat_budget_reserve_pct',
    'kernel_lease_queue_grace_ms',
    'kernel_lease',
  ]) {
    assert.equal(Object.hasOwn(normalizePoolRouting({}), deadDefault), false)
  }

  pool.reloadConfig({ fallback_wait_timeout_ms: null, strategy: 'fill' })
  assert.equal(Object.hasOwn(pool.config, 'sticky_wait_timeout_ms'), false)
  assert.equal(pool.config.fallback_wait_timeout_ms, 30000)
  assert.equal(pool.config.strategy, 'fill')

  const norm = normalizePoolRouting({ strategy: 'unknown', max_primary_sessions: 3, max_subagents_per_session: 2 })
  assert.equal(norm.strategy, 'balanced')
  assert.equal(norm.max_primary_sessions, 3)
  assert.equal(norm.max_subagents_per_session, 2)
})

test('formatPoolSelectionSummary, quotaGuardLevel, and familyLimitsOf', () => {
  assert.equal(formatPoolSelectionSummary({}), '')
  assert.equal(
    formatPoolSelectionSummary({
      reason: 'all_accounts_busy',
      soonest_available_ms: 10_064_000,
      sticky_cleared: true,
    }),
    'all_accounts_busy soonest=10064s sticky_cleared',
  )
  assert.equal(
    formatPoolSelectionSummary({ reason: 'no_eligible_accounts', eligible: 0 }),
    'no_eligible_accounts eligible=0',
  )

  assert.throws(
    () => validateQuotaRoutingPatch({ quota: { exhaustion_guard_new_session: 0.96, exhaustion_guard_stop: 0.9 } }),
    {
      code: 'invalid_quota_config',
    },
  )
  const cfg = quotaGuardConfigOf({
    exhaustion_guard: true,
    exhaustion_guard_new_session: 0.85,
    exhaustion_guard_stop: 0.95,
  })
  assert.equal(quotaGuardLevel({ '5h': { utilization: 0.5 } }, cfg).level, 'open')
  assert.equal(quotaGuardLevel({ '5h': { utilization: 0.9 } }, cfg).level, 'continuing')
  assert.equal(quotaGuardLevel({ '5h': { utilization: 0.96 } }, cfg).level, 'stop')

  const limits = familyLimitsOf(
    { id: 'vm-x', policy: { maxPrimarySessionsOverride: true, maxPrimarySessions: 4 } },
    { max_primary_sessions: 2, max_subagents_per_session: 1 },
    8,
  )
  assert.equal(limits.primary, 4)
  assert.equal(limits.subagents, 1)
  assert.equal(limits.seats, 4)
  assert.equal(accountIdOf({ id: 'vm-x', claude: { account_uuid: 'acc-uuid-1' } }), 'acc-uuid-1')
})

test('FailoverRunner helper exports remain intact and legacy sessionTails is permanently deleted', () => {
  const runner = new FailoverRunner({ scheduler: null })
  assert.equal(runner.sessionTails, undefined, 'FailoverRunner.sessionTails must not exist in M3')
  assert.equal(typeof runner.waitForSessionTurn, 'undefined', 'legacy waitForSessionTurn must not exist')

  const overloaded = poolOverloadedError({ reason: 'pool_busy', retry_after_ms: 2500 })
  assert.equal(overloaded.status, 529)
  assert.equal(overloaded.retryAfterSec, 3)

  const adopted = adoptProviderResponseHeaders({
    ok: false,
    headers: { 'x-existing': '1' },
    providerResult: { response_headers: { 'X-Existing': '2', 'retry-after': '15' } },
  })
  assert.equal(adopted.headers['x-existing'], '1')
  assert.equal(adopted.headers['retry-after'], '15')

  assert.equal(typeof vmTimeoutTracker.recordTimeout, 'function')
  assert.equal(typeof opaque429Tracker.record, 'function')
})

// ---------------------------------------------------------------------------
// 2. Strict D4 Fail-Closed (503 scheduler_unavailable, zero Node fallback)
// ---------------------------------------------------------------------------

test('D4 Fail-Closed: PoolScheduler and FailoverRunner throw/return 503 scheduler_unavailable when runtime is missing', async (t) => {
  const root = makeProject()
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const pool = new PoolScheduler({ projectRoot: root, schedulerRuntime: null })

  await assert.rejects(
    () => pool.selectAndReserve({ model: 'claude-sonnet-4-6', allowWait: false }),
    (err) => err instanceof SchedulerUnavailableError && err.code === 'scheduler_unavailable' && err.status === 503,
  )
  await assert.rejects(
    () => pool.peekAccount({ model: 'claude-sonnet-4-6' }),
    (err) => err instanceof SchedulerUnavailableError && err.code === 'scheduler_unavailable' && err.status === 503,
  )

  let attempted = false
  const runner = new FailoverRunner({ scheduler: pool, schedulerRuntime: null })
  const res = await runner.run({
    requestId: `req-no-rt-${++reqSeq}`,
    model: 'claude-sonnet-4-6',
    callAttempt: async () => {
      attempted = true
      return { ok: true, status: 200 }
    },
  })
  assert.equal(attempted, false, 'must never invoke callAttempt without Rust scheduler')
  assert.equal(res.ok, false)
  assert.equal(res.status, 503)
  assert.equal(res.retryAfterSec, 1)
  assert.equal(res.body?.error?.code, 'scheduler_unavailable')
})

// ---------------------------------------------------------------------------
// 3. Authoritative Rust kin-scheduler dispatch via PoolScheduler & FailoverRunner
// ---------------------------------------------------------------------------

test('PoolScheduler.selectAndReserve, peekAccount, weight tier priority, excluded set, and release via real Rust', async (t) => {
  const root = makeProject([
    { id: 'vm-low', accountId: 'acc-low', policy: { priority: 2, weight: 10, maxConcurrency: 2 } },
    { id: 'vm-high', accountId: 'acc-high', policy: { priority: 9, weight: 10, maxConcurrency: 2 } },
    { id: 'vm-stopped', accountId: 'acc-stop', status: 'stopped', policy: { priority: 10, maxConcurrency: 2 } },
  ])
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  await syncProjectToRust(root)

  const pool = new PoolScheduler({ projectRoot: root, schedulerRuntime: sharedRuntime })

  // Read-only peekAccount returns highest weight tier schedulable node and reserves zero inflight.
  const peeked = await pool.peekAccount({ model: 'claude-sonnet-4-6' })
  assert.equal(peeked.ok, true)
  assert.equal(peeked.vmId, 'vm-high')
  assert.equal(Object.keys(pool.snapshot().inflight).length, 0)

  // selectAndReserve picks vm-high (tier 9 > tier 2; vm-stopped excluded by telemetry).
  const first = await pool.selectAndReserve({
    requestId: `req-sel-${++reqSeq}`,
    model: 'claude-sonnet-4-6',
    allowWait: false,
  })
  assert.equal(first.ok, true)
  assert.equal(first.vmId, 'vm-high')
  assert.equal(first.accountId, 'acc-high')
  assert.equal(first.kernelLease, undefined, 'legacy Node kernelLease field is removed in M3')
  assert.ok(first.leaseId)
  assert.equal(pool.snapshot().inflight['acc-high'], 1)
  first.release()
  assert.equal(pool.snapshot().inflight['acc-high'], undefined)

  // Explicit exclusion routes cleanly to vm-low.
  const second = await pool.selectAndReserve({
    requestId: `req-sel-${++reqSeq}`,
    model: 'claude-sonnet-4-6',
    excluded: new Set(['vm-high']),
    allowWait: false,
  })
  assert.equal(second.ok, true)
  assert.equal(second.vmId, 'vm-low')
  second.release()
})

test('FailoverRunner performs atomic Rust /schedule/switch on pre-commit 500 and preserves SessionGate FIFO', async (t) => {
  const root = makeProject([
    { id: 'vm-a', accountId: 'acc-a', policy: { priority: 8, maxConcurrency: 4 } },
    { id: 'vm-b', accountId: 'acc-b', policy: { priority: 4, maxConcurrency: 4 } },
  ])
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  await syncProjectToRust(root)

  const pool = new PoolScheduler({ projectRoot: root, schedulerRuntime: sharedRuntime })
  const runner = new FailoverRunner({
    scheduler: pool,
    schedulerRuntime: sharedRuntime,
    config: { max_same_account_retries: 0, max_account_switches: 2, total_retry_deadline_ms: 5000 },
  })

  // 1. Pre-commit 500 on vm-a triggers atomic switch to vm-b and returns 200.
  const triedVms = []
  const switchRes = await runner.run({
    requestId: `req-sw-${++reqSeq}`,
    model: 'claude-sonnet-4-6',
    canonicalBody: { model: 'claude-sonnet-4-6', messages: [{ role: 'user', content: 'hi' }] },
    inboundIdentity: { sessionId: '11111111-1111-4111-8111-111111111111', machineId: 'mac-pool-1' },
    callAttempt: async ({ candidate, onFirstByte }) => {
      triedVms.push(candidate.vmId)
      if (candidate.vmId === 'vm-a') {
        return {
          ok: false,
          status: 500,
          committed: false,
          body: { type: 'error', error: { type: 'api_error', code: 'overloaded', message: 'upstream 500' } },
        }
      }
      onFirstByte?.()
      return {
        ok: true,
        status: 200,
        committed: true,
        terminalState: 'verified',
        body: {
          id: 'msg_ok',
          type: 'message',
          role: 'assistant',
          model: 'claude-sonnet-4-6',
          content: [{ type: 'text', text: 'switched ok' }],
          stop_reason: 'end_turn',
          usage: { input_tokens: 5, output_tokens: 3 },
        },
      }
    },
  })
  assert.equal(switchRes.ok, true)
  assert.equal(switchRes.vmId, 'vm-b')
  assert.deepEqual(triedVms, ['vm-a', 'vm-b'])

  // 2. Concurrent same session_id executes strictly FIFO (max concurrent === 1) via Rust SessionGate.
  await sharedRuntime.unrestNode(formatNodeKey('claude_vm', 'vm-a')).catch(() => {})
  const sharedSessionId = '22222222-2222-4222-8222-222222222222'
  let active = 0
  let peak = 0
  const order = []
  const runTurn = (label, delayMs) =>
    runner.run({
      requestId: `req-fifo-${++reqSeq}`,
      model: 'claude-sonnet-4-6',
      canonicalBody: { model: 'claude-sonnet-4-6', messages: [{ role: 'user', content: label }] },
      inboundIdentity: { sessionId: sharedSessionId, machineId: 'mac-fifo-1' },
      callAttempt: async ({ candidate, onFirstByte }) => {
        active += 1
        peak = Math.max(peak, active)
        order.push(`${label}:start:${candidate.vmId}`)
        onFirstByte?.()
        await new Promise((r) => setTimeout(r, delayMs))
        order.push(`${label}:end`)
        active -= 1
        return {
          ok: true,
          status: 200,
          committed: true,
          terminalState: 'verified',
          body: {
            id: `msg_${label}`,
            type: 'message',
            role: 'assistant',
            model: 'claude-sonnet-4-6',
            content: [{ type: 'text', text: label }],
            stop_reason: 'end_turn',
            usage: { input_tokens: 2, output_tokens: 2 },
          },
        }
      },
    })

  const p1 = runTurn('t1', 80)
  await new Promise((r) => setTimeout(r, 15))
  const p2 = runTurn('t2', 20)
  const [r1, r2] = await Promise.all([p1, p2])
  assert.equal(r1.ok, true)
  assert.equal(r2.ok, true)
  assert.equal(peak, 1, `expected strict FIFO peak=1, got ${peak} (${order.join(' -> ')})`)
  assert.equal(r2.vmId, r1.vmId, 'L1 session sticky must keep turn 2 on the committed VM of turn 1')
})

test('FailoverRunner enforces admin-only pinVmId and PoolScheduler quota restriction telemetry sync', async (t) => {
  const root = makeProject([
    { id: 'vm-1', accountId: 'acc-1', policy: { priority: 9, maxConcurrency: 2 } },
    { id: 'vm-2', accountId: 'acc-2', policy: { priority: 1, maxConcurrency: 2 } },
  ])
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  await syncProjectToRust(root)

  const repo = new MemoryRuntimeRepo()
  const pool = new PoolScheduler({ projectRoot: root, runtimeRepo: repo, schedulerRuntime: sharedRuntime })
  const runner = new FailoverRunner({
    scheduler: pool,
    schedulerRuntime: sharedRuntime,
    config: { max_same_account_retries: 0, total_retry_deadline_ms: 2000 },
  })

  // Admin diagnostic pin bypasses tier 9 and selects tier 1 vm-2 directly.
  const pinned = await runner.run({
    requestId: `req-pin-admin-${++reqSeq}`,
    model: 'claude-sonnet-4-6',
    pinVmId: 'vm-2',
    isAdminDiagnostic: true,
    callAttempt: async ({ candidate, onFirstByte }) => {
      onFirstByte?.()
      return {
        ok: true,
        status: 200,
        committed: true,
        terminalState: 'verified',
        body: {
          id: 'msg_pin',
          type: 'message',
          role: 'assistant',
          model: 'claude-sonnet-4-6',
          content: [{ type: 'text', text: 'pinned' }],
          stop_reason: 'end_turn',
          usage: { input_tokens: 1, output_tokens: 1 },
        },
      }
    },
  })
  assert.equal(pinned.ok, true)
  assert.equal(pinned.vmId, 'vm-2')

  // Non-admin pinVmId is rejected by Rust (403) without invoking callAttempt.
  let nonAdminCalled = false
  const denied = await runner.run({
    requestId: `req-pin-denied-${++reqSeq}`,
    model: 'claude-sonnet-4-6',
    pinVmId: 'vm-2',
    isAdminDiagnostic: false,
    callAttempt: async () => {
      nonAdminCalled = true
      return { ok: true, status: 200 }
    },
  })
  assert.equal(nonAdminCalled, false)
  assert.equal(denied.ok, false)
  assert.equal(denied.status, 403)

  // Tenant / strict pool scope isolation via SchedulerPoolsRepo + real Rust snapshot.
  const dbDir = fs.mkdtempSync(path.join(os.tmpdir(), 'pool-sched-db-'))
  const testDb = await openTestDatabase({ dataDir: dbDir, prefix: 'pool_sched' })
  const keyStore = new ApiKeyStore({ dataDir: dbDir, db: testDb.db })
  t.after(async () => {
    try {
      keyStore.close?.()
    } catch {}
    await testDb.close()
    fs.rmSync(dbDir, { recursive: true, force: true })
  })
  const poolsRepo = new SchedulerPoolsRepo(keyStore.db)
  const poolOnly2 = poolsRepo.insert({
    id: 'pool_only_vm2',
    name: 'Only VM2',
    provider_scope: 'anthropic',
  })
  poolsRepo.setMembers(poolOnly2.id, [{ node_type: 'claude_vm', node_id: 'vm-2' }])
  await syncProjectToRust(root, poolsRepo)

  const scoped = await pool.selectAndReserve({
    requestId: `req-pool-scope-${++reqSeq}`,
    model: 'claude-sonnet-4-6',
    originPoolId: 'pool_only_vm2',
    apiKeyKind: 'managed',
    apiKeyRecord: {
      id: 'k-only-2',
      pool_binding_mode: 'strict_pool',
      default_pool_id: 'pool_only_vm2',
      allowed_pool_ids: ['pool_only_vm2'],
    },
    allowWait: false,
  })
  assert.equal(scoped.ok, true)
  assert.equal(scoped.vmId, 'vm-2')
  scoped.release()
  activePoolsRepo = null
})

test('PoolScheduler.markSuccess skips clearVmAuthCooldown on clean VMs and clears active auth cooldown once', (t) => {
  const root = makeProject([
    { id: 'vm-clean', accountId: 'acc-clean' },
    {
      id: 'vm-parked',
      accountId: 'acc-parked',
      claude: {
        temp_unschedulable_until: Date.now() + 60_000,
        temp_unschedulable_reason: 'authentication_failed_after_refresh',
        oauth_401_generation: 7,
      },
    },
  ])
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))

  const repo = new MemoryRuntimeRepo()
  const pool = new PoolScheduler({ projectRoot: root, runtimeRepo: repo })

  // 1. Clean VM: markSuccess must NOT rewrite vms/vm-clean.json (0 fs write / 0 vmWriteHook)
  const cleanPath = path.join(root, 'vms', 'vm-clean.json')
  const cleanBefore = fs.readFileSync(cleanPath, 'utf8')
  const cleanVm = JSON.parse(cleanBefore)
  const hookedPaths = []
  setVmWriteHook((fp) => hookedPaths.push(fp))
  t.after(() => setVmWriteHook(null))

  pool.markSuccess({ accountId: 'acc-clean', vmId: 'vm-clean', vm: cleanVm })
  assert.equal(hookedPaths.length, 0, 'clean VM markSuccess must not rewrite vms/*.json')
  assert.equal(fs.readFileSync(cleanPath, 'utf8'), cleanBefore)

  // 2. Parked VM with active auth cooldown: first markSuccess clears it once, second is a no-op
  const parkedPath = path.join(root, 'vms', 'vm-parked.json')
  const parkedVm = JSON.parse(fs.readFileSync(parkedPath, 'utf8'))
  pool.markSuccess({ accountId: 'acc-parked', vmId: 'vm-parked', vm: parkedVm })
  assert.equal(hookedPaths.length, 1, 'VM with active auth cooldown must clear vms/*.json once')
  const afterClear = JSON.parse(fs.readFileSync(parkedPath, 'utf8'))
  assert.equal(afterClear.claude.temp_unschedulable_until, undefined)
  assert.equal(afterClear.claude.temp_unschedulable_reason, undefined)
  assert.equal(afterClear.claude.oauth_401_generation, undefined)

  // Second markSuccess on the now-clean VM must not rewrite disk again
  pool.markSuccess({ accountId: 'acc-parked', vmId: 'vm-parked', vm: parkedVm })
  assert.equal(hookedPaths.length, 1, 'subsequent markSuccess after clear must be a no-op')
})

test('vm-db-sync PG mode offloads single-VM writes to async pgPool UNNEST and avoids 200-VM fs.watch storms', async (t) => {
  const root = makeProject([
    { id: 'vm-01', accountId: 'acc-01' },
    { id: 'vm-02', accountId: 'acc-02' },
    { id: 'vm-03', accountId: 'acc-03' },
  ])
  const pgQueries = []
  const mockPgPool = {
    async query(sql, params) {
      const text = String(sql)
      pgQueries.push({ sql: text, params })
      if (/SELECT id, file_mtime_ms FROM vms/i.test(text)) {
        return { rows: [] }
      }
      return { rows: [], rowCount: 1 }
    },
  }
  resetVmDbSyncState()
  setVmDbSyncPgPool(mockPgPool)
  setVmWriteHook((fp) => {
    syncVmFile(fp)
  })
  t.after(async () => {
    stopVmWatch()
    setVmWriteHook(null)
    await flushVmDbSyncAsync().catch(() => {})
    setVmDbSyncPgPool(null)
    resetVmDbSyncState()
    fs.rmSync(root, { recursive: true, force: true })
  })

  // 1. Write-through on a single VM upserts ONLY that single vmId asynchronously via pgPool UNNEST
  const vm1Path = path.join(root, 'vms', 'vm-01.json')
  const vm1 = JSON.parse(fs.readFileSync(vm1Path, 'utf8'))
  vm1.name = 'vm-01-updated'
  atomicWriteJson(vm1Path, vm1, { mode: 0o600 })
  const res = await flushVmDbSyncAsync()
  assert.equal(res.upserted, 1)
  const upsertCall = pgQueries.find((q) => /INSERT INTO vms[\s\S]*UNNEST/i.test(q.sql))
  assert.ok(upsertCall, 'PG vm-db-sync must use async UNNEST upsert')
  assert.deepEqual(upsertCall.params[0], ['vm-01'], 'must only upsert the single changed vmId')
  assert.deepEqual(upsertCall.params[1], ['vm-01-updated'])
  assert.equal(
    /access_token|refresh_token|session_key/i.test(upsertCall.sql),
    false,
    'dead token columns must not be written by PG UNNEST',
  )
  assert.equal(upsertCall.params.length, 21)
  const storedJson = JSON.parse(upsertCall.params[15][0])
  assert.equal(storedJson.claude.access_token, undefined, 'vm_json must strip credential secrets')
  assert.equal(storedJson.claude.has_access, true)

  // 2. fs.watch ignores temp files & only syncs externally edited VM (never all VMs)
  pgQueries.length = 0
  assert.equal(startVmWatch(root), true)
  // Temp file write must be ignored without hitting PG
  const tmpFile = path.join(root, 'vms', '.vm-02.json.tmp')
  fs.writeFileSync(tmpFile, '{"id":"vm-02"}')
  fs.rmSync(tmpFile, { force: true })
  // External edit to vm-02.json (bypassing atomicWriteJson hook) with advancing mtime
  await new Promise((r) => setTimeout(r, 25))
  const vm2Path = path.join(root, 'vms', 'vm-02.json')
  const vm2 = JSON.parse(fs.readFileSync(vm2Path, 'utf8'))
  vm2.name = 'vm-02-external'
  fs.writeFileSync(vm2Path, JSON.stringify(vm2))
  // Wait past 500ms debounce window
  await new Promise((r) => setTimeout(r, 700))
  await flushVmDbSyncAsync()
  const watchUpserts = pgQueries.filter((q) => /INSERT INTO vms[\s\S]*UNNEST/i.test(q.sql))
  assert.equal(watchUpserts.length, 1, 'external edit should trigger a single async PG upsert')
  assert.deepEqual(watchUpserts[0].params[0], ['vm-02'], 'fs.watch must sync ONLY changed vm-02, not vm-01 or vm-03')
})

test('validateQuotaRoutingPatch validates quota.daily_session_gate alongside exhaustion guard', () => {
  validateQuotaRoutingPatch({
    quota: {
      daily_session_gate: {
        enabled: true,
        reset_timezone: 'Asia/Shanghai',
        tier_limits: { default: 10, pro: 20, max_5x: 50, max_20x: 100, team: 80, enterprise: 0 },
      },
    },
  })
  assert.throws(
    () => validateQuotaRoutingPatch({ quota: { daily_session_gate: { reset_timezone: 'Bad/Zone' } } }),
    (err) => err instanceof TypeError && err.code === 'invalid_quota_config',
  )
  assert.throws(
    () => validateQuotaRoutingPatch({ quota: { daily_session_gate: { tier_limits: { pro: -1 } } } }),
    (err) => err instanceof TypeError && err.code === 'invalid_quota_config',
  )
  assert.throws(
    () => validateQuotaRoutingPatch({ quota: { daily_session_gate: { unknown: 1 } } }),
    (err) => err instanceof TypeError && err.code === 'invalid_quota_config',
  )
})

test('shouldGateSchedulerLease gates new Claude leases (including subagent_follow_parent & short probes) and skips continuing/admin-diagnostic/codex', () => {
  const baseReq = { session_id: 'sess-new-1' }
  const claudeRes = (why) => ({
    selected_node: { node_type: 'claude_vm', node_id: 'vm-01' },
    explain: { affinity: { why } },
  })

  // New primary Claude session placements (normal, machine home, busy spill) are gated
  assert.equal(shouldGateSchedulerLease(baseReq, claudeRes('tier_ranked')), true)
  assert.equal(shouldGateSchedulerLease(baseReq, claudeRes('machine_home_hit')), true)
  assert.equal(shouldGateSchedulerLease(baseReq, claudeRes('session_spill_busy')), true)

  // Continuing sessions are NOT gated
  assert.equal(shouldGateSchedulerLease(baseReq, claudeRes('session_hit')), false)
  assert.equal(shouldGateSchedulerLease(baseReq, claudeRes('session_hit_after_wait')), false)
  assert.equal(
    shouldGateSchedulerLease({ ...baseReq, is_ephemeral_probe: true }, claudeRes('ephemeral_follow_session')),
    false,
  )

  // M1 security: caller-supplied parent_session_id MUST NOT exempt new session_ids,
  // even when Rust returned subagent_follow_parent or ephemeral_follow_session
  assert.equal(shouldGateSchedulerLease({ ...baseReq, parent_session_id: 'parent-1' }, claudeRes('tier_ranked')), true)
  assert.equal(
    shouldGateSchedulerLease({ ...baseReq, parent_session_id: 'parent-1' }, claudeRes('subagent_follow_parent')),
    true,
  )
  assert.equal(
    shouldGateSchedulerLease(
      { ...baseReq, is_ephemeral_probe: true, parent_session_id: 'parent-1' },
      claudeRes('ephemeral_follow_session'),
    ),
    true,
  )

  // Server-minted compaction summary_fork following its parent session is exempted,
  // while summary_fork landing via tier_ranked (new slot) is still gated.
  assert.equal(
    shouldGateSchedulerLease(
      { ...baseReq, session_id_source: 'summary_fork', is_ephemeral_probe: true, parent_session_id: 'parent-1' },
      claudeRes('ephemeral_follow_session'),
    ),
    false,
  )
  assert.equal(
    shouldGateSchedulerLease(
      { ...baseReq, session_id_source: 'summary_fork', is_ephemeral_probe: true, parent_session_id: 'parent-1' },
      claudeRes('tier_ranked'),
    ),
    true,
  )

  // M2 security: arbitrary short prompts (`is_ephemeral_probe`) ARE gated; genuine admin diagnostics are NOT gated
  assert.equal(shouldGateSchedulerLease({ ...baseReq, is_ephemeral_probe: true }, claudeRes('tier_ranked')), true)
  assert.equal(
    shouldGateSchedulerLease(
      { ...baseReq, is_admin_diagnostic: true, pin_node_key: 'claude_vm:vm-01' },
      claudeRes('tier_ranked'),
    ),
    false,
  )
  assert.equal(shouldGateSchedulerLease({ ...baseReq, is_admin_diagnostic: true }, claudeRes('tier_ranked')), false)

  // Missing session_id or non-claude_vm node types (Codex / API endpoint) are NOT gated
  assert.equal(shouldGateSchedulerLease({ session_id: '' }, claudeRes('tier_ranked')), false)
  assert.equal(shouldGateSchedulerLease({}, claudeRes('tier_ranked')), false)
  assert.equal(
    shouldGateSchedulerLease(baseReq, {
      selected_node: { node_type: 'codex_vm', node_id: 'vm-codex' },
      explain: { affinity: { why: 'tier_ranked' } },
    }),
    false,
  )
})

test('Phase 1 SSOT: stateless StickyRouter, kernel concurrency extraction, seatSnapshot fallback floor, and fail-closed waitForSlotDrain', async (t) => {
  const { extractKernelMaxConcurrency } = await import('../../src/lib/pool/pool-scheduler.mjs')
  const { StickyRouter } = await import('../../src/lib/pool/sticky-router.mjs')
  const { waitForSlotDrain } = await import('../../src/lib/vm/vm-registry.mjs')

  // 1. shouldGateSchedulerLease exempts session_stand_in_hit and handles parent_session_id trimming cleanly
  assert.equal(
    shouldGateSchedulerLease(
      { session_id: 'sess-standin-1' },
      {
        selected_node: { node_type: 'claude_vm', node_id: 'vm-02' },
        explain: { affinity: { why: 'session_stand_in_hit' } },
      },
    ),
    false,
  )
  assert.equal(
    shouldGateSchedulerLease(
      { session_id: 'sess-ephem-1', parent_session_id: '   ' },
      {
        selected_node: { node_type: 'claude_vm', node_id: 'vm-01' },
        explain: { affinity: { why: 'ephemeral_follow_session' } },
      },
    ),
    false,
  )

  // 2. StickyRouter({ stateless: true }) performs key extraction with zero DB/L1 writes
  const statelessSticky = new StickyRouter({ stateless: true })
  assert.equal(statelessSticky.stateless, true)
  assert.equal(statelessSticky.db, null)
  assert.equal(statelessSticky.repo, null)
  const extracted = statelessSticky.extractKey(
    { headers: { 'x-session-id': 'sess-stateless-1' }, apiKeyRecord: { id: 7 } },
    {},
  )
  assert.ok(String(extracted).includes('sess-stateless-1'))
  const poolKeys = statelessSticky.sessionPoolKeys(
    { headers: {}, apiKeyRecord: { id: 7 } },
    {},
    { sessionId: 'sess-canon-1', deviceId: 'dev-1' },
  )
  assert.equal(poolKeys.stickyKey, 'sess:sess-canon-1')
  assert.equal(statelessSticky.bind('sess:sess-canon-1', { accountId: 'acc-1', vmId: 'vm-01' }), false)
  assert.equal(statelessSticky.resolve('sess:sess-canon-1'), null)
  assert.equal(await statelessSticky.resolveAsync('sess:sess-canon-1'), null)
  assert.equal(statelessSticky.rebindFamily('family2:sess-canon-1', { accountId: 'acc-1', vmId: 'vm-01' }), null)
  assert.equal(statelessSticky.latestParentPoolKey({ apiKeyRecord: { id: 7 } }, { deviceId: 'dev-1' }), null)
  assert.equal(statelessSticky._l1.size, 0)

  // 3. extractKernelMaxConcurrency & normalizePoolRouting
  assert.equal(
    extractKernelMaxConcurrency({
      mode_b_effective_max_builders: 2.9,
      effective_max_builders: 5,
      max_builders: 8,
      max_concurrency: 10,
    }),
    2,
  )
  assert.equal(extractKernelMaxConcurrency({ effective_max_builders: '3', max_concurrency: 8 }), 3)
  assert.equal(extractKernelMaxConcurrency({ max_builders: 4 }), 4)
  assert.equal(extractKernelMaxConcurrency({ max_concurrency: 6 }), 6)
  assert.equal(extractKernelMaxConcurrency({ max_concurrency: 0 }), null)
  assert.equal(extractKernelMaxConcurrency({ max_concurrency: 500 }), null)
  assert.equal(extractKernelMaxConcurrency(null), null)

  assert.equal(normalizePoolRouting({ unbound_idle_first_window_seconds: 0 }).unbound_idle_first_window_seconds, 0)
  assert.equal(
    normalizePoolRouting({ unbound_idle_first_window_seconds: 999999 }).unbound_idle_first_window_seconds,
    86400,
  )
  assert.equal(
    Object.prototype.hasOwnProperty.call(
      normalizePoolRouting({ unbound_idle_first_window_seconds: null }),
      'unbound_idle_first_window_seconds',
    ),
    false,
  )

  // 4. PoolScheduler liveVmInflightMap, totalVmInflight, seatSnapshot fallback floor, and waitForSlotDrain
  const root = makeProject()
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))

  let completelyUnavailable = false
  let authoritativeResult = { ok: false, snapshot: null, reason: 'live_snapshot_unavailable' }
  const mockRuntime = {
    isCompletelyUnavailable: () => completelyUnavailable,
    peekLiveSnapshot: () => null,
    fetchLiveSnapshot: async () => null,
    fetchAuthoritativeLiveSnapshot: async () => authoritativeResult,
  }
  const sched = new PoolScheduler({
    projectRoot: root,
    runtimeRepo: new MemoryRuntimeRepo(),
    schedulerRuntime: mockRuntime,
  })
  sched.bumpVmInflight('vm-01', 1)

  // While Rust sidecar is alive (isCompletelyUnavailable() === false), cold liveSnap NEVER fabricates seats from vmInflight
  const coldSeats = sched.seatSnapshot(null)
  assert.deepEqual(coldSeats.seats, {})
  assert.deepEqual(coldSeats.codex_seats, {})

  // When Rust sidecar is genuinely down (isCompletelyUnavailable() === true), vmInflight floor activates
  completelyUnavailable = true
  const fallbackSeats = sched.seatSnapshot(null)
  assert.equal(fallbackSeats.seats['vm-01']?.inflight, 1)
  completelyUnavailable = false
  sched.bumpVmInflight('vm-01', -1)
  assert.equal(sched.vmInflight.size, 0)

  const liveSnapWithBoth = {
    ok: true,
    global_queue_depth: 2,
    queue_max: 50,
    nodes: [
      {
        node_key: 'claude_vm:vm-01',
        node_type: 'claude_vm',
        node_id: 'vm-01',
        schedulable: true,
        in_flight: 1,
        effective_in_flight: 3,
        max_concurrency: 4,
        effective_max_concurrency: 2,
        max_sessions: 2,
        active_sessions: 1,
        sessions: [{ session_id: 's-claude-1', inflight: 1, is_primary: true }],
      },
      {
        node_key: 'codex_vm:vm-codex-1',
        node_type: 'codex_vm',
        node_id: 'vm-codex-1',
        schedulable: true,
        in_flight: 2,
        effective_in_flight: 2,
        max_concurrency: 4,
        effective_max_concurrency: 4,
        max_sessions: 4,
        active_sessions: 2,
        sessions: [{ session_id: 's-codex-1', inflight: 2, is_primary: true }],
      },
    ],
    pools: [],
  }
  assert.equal(sched.totalVmInflight('vm-01', liveSnapWithBoth, { includeExternal: false }), 1)
  assert.equal(sched.totalVmInflight('vm-01', liveSnapWithBoth, { includeExternal: true }), 3)
  assert.equal(sched.totalVmInflight('vm-codex-1', liveSnapWithBoth), 2)
  assert.equal(sched.liveVmInflightMap(liveSnapWithBoth).get('vm-codex-1'), 2)

  const richSeats = sched.seatSnapshot(liveSnapWithBoth)
  assert.equal(richSeats.seats['vm-01']?.seats_used, 1)
  assert.equal(richSeats.codex_seats['vm-codex-1']?.seats_used, 2)
  assert.equal(richSeats.codex_seats['vm-codex-1']?.inflight, 2)

  // waitForSlotDrain fails closed when authoritative live snapshot RPC fails even with vmInflight = 0
  const drainFailed = await waitForSlotDrain(sched, ['vm-codex-1'], { timeoutMs: 50 })
  assert.equal(drainFailed.ok, false)
  assert.equal(drainFailed.reason, 'live_snapshot_unavailable')

  // waitForSlotDrain blocks while Rust reports an active codex_vm lease
  authoritativeResult = { ok: true, snapshot: liveSnapWithBoth, reason: null }
  const drainBusy = await waitForSlotDrain(sched, ['vm-codex-1'], { timeoutMs: 50 })
  assert.equal(drainBusy.ok, false)
  assert.equal(drainBusy.inflight, 2)

  // waitForSlotDrain succeeds once Rust authoritative live snapshot confirms 0 in-flight
  authoritativeResult = {
    ok: true,
    snapshot: {
      ...liveSnapWithBoth,
      nodes: liveSnapWithBoth.nodes.map((n) => ({ ...n, in_flight: 0, effective_in_flight: 0 })),
    },
    reason: null,
  }
  const drainIdle = await waitForSlotDrain(sched, ['vm-codex-1'], { timeoutMs: 50 })
  assert.equal(drainIdle.ok, true)
  assert.equal(drainIdle.inflight, 0)
})

function makeNamedPoolRankNode(id, type = 'claude_vm') {
  return {
    node_key: `${type}:${id}`,
    node_type: type,
    node_id: id,
    schedulable: true,
    in_flight: 1,
    effective_in_flight: 1,
    max_concurrency: 4,
    effective_max_concurrency: 4,
    max_sessions: 10,
    active_sessions: 1,
    sessions: [],
  }
}

test('PoolScheduler.seatSnapshot prefers enabled named pools over __virtual_claude__ for queue_depth and schedule_rank (#2792)', () => {
  const disabledPools = new Set(['pool_disabled'])
  const sched = new PoolScheduler({
    schedulerRuntime: {
      isPoolEnabled: (poolId) => !disabledPools.has(poolId),
    },
  })

  const liveSnap = {
    ok: true,
    global_queue_depth: 6,
    queue_max: 50,
    nodes: [
      makeNamedPoolRankNode('vm-named-1'),
      makeNamedPoolRankNode('vm-multi-1'),
      makeNamedPoolRankNode('vm-virtual-only'),
      makeNamedPoolRankNode('vm-codex-1', 'codex_vm'),
    ],
    pools: [
      {
        pool_id: VIRTUAL_POOL_IDS.all,
        queue_depth: 0,
        ranked_nodes: [
          { node_key: 'claude_vm:vm-named-1', rank: 9 },
          { node_key: 'claude_vm:vm-virtual-only', rank: 8 },
          { node_key: 'codex_vm:vm-codex-1', rank: 7 },
        ],
      },
      {
        pool_id: VIRTUAL_POOL_IDS.claude,
        queue_depth: 0,
        ranked_nodes: [
          { node_key: 'claude_vm:vm-named-1', rank: 3 },
          { node_key: 'claude_vm:vm-multi-1', rank: 4 },
          { node_key: 'claude_vm:vm-virtual-only', rank: 2 },
        ],
      },
      {
        pool_id: VIRTUAL_POOL_IDS.codex,
        queue_depth: 1,
        ranked_nodes: [{ node_key: 'codex_vm:vm-codex-1', rank: 1 }],
      },
      {
        // Disabled named pool must be ignored even if listed in live snapshot.
        pool_id: 'pool_disabled',
        queue_depth: 99,
        ranked_nodes: [{ node_key: 'claude_vm:vm-virtual-only', rank: 1 }],
      },
      {
        pool_id: 'pool_prod_a',
        queue_depth: 0,
        ranked_nodes: [
          { node_key: 'claude_vm:vm-named-1', rank: 1 },
          { node_key: 'claude_vm:vm-multi-1', rank: 2 },
        ],
      },
      {
        pool_id: 'pool_prod_busy',
        queue_depth: 5,
        ranked_nodes: [{ node_key: 'claude_vm:vm-multi-1', rank: null, exclude_reason: 'concurrency_full' }],
      },
    ],
  }

  const snap = sched.seatSnapshot(liveSnap)

  // 1. VM in named pool takes rank from named pool instead of __virtual_claude__ (even when queue_depth is 0).
  assert.equal(snap.seats['vm-named-1'].schedule_rank, 1)
  assert.equal(snap.seats['vm-named-1'].schedule_rank_reason, 'eligible')
  assert.equal(snap.seats['vm-named-1'].queue_depth, 0)

  // 2. VM in multiple enabled named pools surfaces the deepest queue and that pool's rank/reason.
  assert.equal(snap.seats['vm-multi-1'].queue_depth, 5)
  assert.equal(snap.seats['vm-multi-1'].schedule_rank, null)
  assert.equal(snap.seats['vm-multi-1'].schedule_rank_reason, 'concurrency_full')

  // 3. VM only in disabled named pool + virtual pools ignores disabled pool and uses __virtual_claude__ (not __virtual_all__).
  assert.equal(snap.seats['vm-virtual-only'].queue_depth, 0)
  assert.equal(snap.seats['vm-virtual-only'].schedule_rank, 2)

  // 4. Codex VM falls back to __virtual_codex__ rather than __virtual_all__.
  assert.equal(snap.codex_seats['vm-codex-1'].queue_depth, 1)
  assert.equal(snap.codex_seats['vm-codex-1'].schedule_rank, 1)
})

test('PoolScheduler.seatSnapshot prefers active named-pool membership over disabled membership in another named pool (#2792)', () => {
  const sched = new PoolScheduler()
  const snap = sched.seatSnapshot({
    ok: true,
    global_queue_depth: 0,
    queue_max: 50,
    nodes: [makeNamedPoolRankNode('vm-shared')],
    pools: [
      {
        pool_id: 'pool_where_member_off',
        queue_depth: 3,
        ranked_nodes: [{ node_key: 'claude_vm:vm-shared', rank: null, exclude_reason: 'disabled' }],
      },
      {
        pool_id: 'pool_where_member_on',
        queue_depth: 1,
        ranked_nodes: [{ node_key: 'claude_vm:vm-shared', rank: 1 }],
      },
    ],
  })

  assert.equal(snap.seats['vm-shared'].queue_depth, 1)
  assert.equal(snap.seats['vm-shared'].schedule_rank, 1)
  assert.equal(snap.seats['vm-shared'].schedule_rank_reason, 'eligible')
})

test('SchedulerRuntime.buildConfigSnapshot inherits global inference.session_slots for unpinned Claude VMs while respecting V4 & wrap bounds (#2857)', (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2-sess-2857-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  fs.mkdirSync(path.join(root, 'vms'), { recursive: true })

  const oldMax20 = {
    id: 'vm-old-max20',
    kernel: 'crag-debian13',
    dataplane: 'crag',
    status: 'running',
    schedulable: true,
    claude: { has_access: true, account_tier: 'max', rate_limit_tier: 'default_claude_max_20x' },
    policy: {
      sessionSlots: 20,
      sessionSlotsOverride: false,
      maxSessions: 0,
      sessionsOverride: false,
      maxConcurrency: 5,
      concurrencyOverride: false,
    },
  }
  const newMax20 = {
    id: 'vm-new-max20',
    kernel: 'crag-debian13',
    dataplane: 'crag',
    status: 'running',
    schedulable: true,
    claude: { has_access: true, account_tier: 'max', rate_limit_tier: 'default_claude_max_20x' },
    policy: {
      maxSessions: 0,
      sessionsOverride: false,
      maxConcurrency: 5,
      concurrencyOverride: false,
    },
  }
  const newMax5x = {
    id: 'vm-new-max5x',
    kernel: 'crag-debian13',
    dataplane: 'crag',
    status: 'running',
    schedulable: true,
    machine: { memory: '512m', pids_limit: 256 },
    claude: { has_access: true, account_tier: 'max', rate_limit_tier: 'default_claude_max_5x' },
    policy: {
      maxSessions: 0,
      sessionsOverride: false,
      maxConcurrency: 5,
      concurrencyOverride: false,
    },
  }
  const pinnedVm = {
    id: 'vm-pinned-8',
    kernel: 'crag-debian13',
    dataplane: 'crag',
    status: 'running',
    schedulable: true,
    claude: { has_access: true, account_tier: 'max', rate_limit_tier: 'default_claude_max_20x' },
    policy: {
      sessionSlots: 8,
      sessionSlotsOverride: true,
      maxSessions: 0,
      sessionsOverride: false,
      maxConcurrency: 5,
      concurrencyOverride: false,
    },
  }
  const sizedWrapMax20 = {
    id: 'vm-wrap-max20',
    dataplane: 'wrap',
    status: 'running',
    schedulable: true,
    machine: { memory: '8g', pids_limit: 1408 },
    claude: { has_access: true, account_tier: 'max', rate_limit_tier: 'default_claude_max_20x' },
    policy: {
      maxSessions: 0,
      sessionsOverride: false,
      maxConcurrency: 5,
      concurrencyOverride: false,
    },
  }

  for (const vm of [oldMax20, newMax20, newMax5x, pinnedVm, sizedWrapMax20]) {
    fs.writeFileSync(path.join(root, 'vms', `${vm.id}.json`), JSON.stringify(vm))
  }

  let routing = {
    concurrency: { default_max_per_account: 5 },
    inference: { engine: 'rust', session_slots: 20 },
    codex: { quota: { max_concurrency: 3, max_sessions: 0 } },
  }

  const runtime = createSchedulerRuntime({
    cfg: { paths: { project: root } },
    getRoutingConfig: () => routing,
    getVms: () => [
      ...listVms(root, routing),
      {
        id: 'vm-legacy-wrap',
        dataplane: 'wrap',
        status: 'running',
        schedulable: true,
        runtime: { type: 'docker' },
      },
      {
        id: 'vm-codex-unlim',
        platform: 'openai',
        status: 'running',
        max_concurrency: 3,
        max_sessions: 0,
        max_sessions_override: false,
      },
    ],
    client: { isStandby: true, stopped: true },
    telemetryIntervalMs: 0,
  })

  const snap20 = runtime.buildConfigSnapshot()
  const byId20 = new Map(snap20.nodes.map((n) => [n.node_id, n]))
  const listed20 = new Map(listVms(root, routing).map((v) => [v.id, v]))

  // Newly created Max 20x slot inherits 20 (matching old slot & seatCapOf) even when tier max_concurrency is 5.
  assert.equal(byId20.get('vm-old-max20').capacity.max_concurrency, 5)
  assert.equal(byId20.get('vm-old-max20').capacity.max_sessions, 20)
  assert.equal(byId20.get('vm-new-max20').capacity.max_concurrency, 5)
  assert.equal(byId20.get('vm-new-max20').capacity.max_sessions, 20)
  assert.equal(
    byId20.get('vm-new-max20').capacity.max_sessions,
    seatCapOf(listed20.get('vm-new-max20'), 20, null, routing),
  )
  // 512m Max 5x V4 headless slot is bounded by plan/effectiveSlotCount (12), not over-allocated to 20 or stuck at 5.
  assert.equal(byId20.get('vm-new-max5x').capacity.max_sessions, 12)
  // Pinned VM keeps 8; sized 8g Max 20x wrap VM gets 20; bare 512m legacy wrap VM keeps maxConc=5; Codex keeps maxConc=3.
  assert.equal(byId20.get('vm-pinned-8').capacity.max_sessions, 8)
  assert.equal(byId20.get('vm-wrap-max20').capacity.max_sessions, 20)
  assert.equal(byId20.get('vm-legacy-wrap').capacity.max_sessions, 5)
  assert.equal(byId20.get('vm-codex-unlim').capacity.max_sessions, 3)

  // Lowering global inference.session_slots to 10 clamps both old & new following VMs while keeping pinned VM at 8.
  routing = { ...routing, inference: { engine: 'rust', session_slots: 10 } }
  const byId10 = new Map(runtime.buildConfigSnapshot().nodes.map((n) => [n.node_id, n]))
  assert.equal(byId10.get('vm-old-max20').capacity.max_sessions, 10)
  assert.equal(byId10.get('vm-new-max20').capacity.max_sessions, 10)
  assert.equal(byId10.get('vm-new-max5x').capacity.max_sessions, 10)
  assert.equal(byId10.get('vm-wrap-max20').capacity.max_sessions, 10)
  assert.equal(byId10.get('vm-pinned-8').capacity.max_sessions, 8)
})

test('PoolScheduler.seatSnapshot maps held_until_ms to held state and virtual pools honor sticky wait + 300s Claude hold default', () => {
  const sched = new PoolScheduler({ schedulerRuntime: { isPoolEnabled: () => true } })
  const heldUntilMs = 1_790_000_300_000
  const liveSnap = {
    ok: true,
    nodes: [
      {
        node_key: 'claude_vm:vm-held',
        node_type: 'claude_vm',
        node_id: 'vm-held',
        schedulable: true,
        in_flight: 1,
        effective_in_flight: 1,
        max_concurrency: 2,
        effective_max_concurrency: 2,
        max_sessions: 2,
        active_sessions: 2,
        sessions: [
          { session_id: 'sess-active', inflight: 1, is_primary: true, held_until_ms: heldUntilMs },
          { session_id: 'sess-idle-held', inflight: 0, is_primary: true, held_until_ms: heldUntilMs },
        ],
      },
      {
        node_key: 'codex_vm:cx-held',
        node_type: 'codex_vm',
        node_id: 'cx-held',
        schedulable: true,
        in_flight: 0,
        effective_in_flight: 0,
        max_concurrency: 2,
        effective_max_concurrency: 2,
        max_sessions: 2,
        active_sessions: 1,
        sessions: [{ session_id: 'sess-cx-held', inflight: 0, is_primary: true, held_until_ms: heldUntilMs }],
      },
    ],
    pools: [],
  }
  const snap = sched.seatSnapshot(liveSnap)
  assert.equal(snap.seats['vm-held'].seats_used, 2)
  assert.equal(snap.seats['vm-held'].sessions[0].state, 'active')
  assert.equal(snap.seats['vm-held'].sessions[0].held_until, heldUntilMs)
  assert.equal(snap.seats['vm-held'].sessions[1].state, 'held')
  assert.equal(snap.seats['vm-held'].sessions[1].held_until, heldUntilMs)
  assert.equal(snap.codex_seats['cx-held'].seats_used, 1)
  assert.equal(snap.codex_seats['cx-held'].sessions[0].state, 'held')
  assert.equal(snap.codex_seats['cx-held'].sessions[0].held_until, heldUntilMs)

  let routing = { pool: {}, sticky: { enabled: true } }
  const runtime = createSchedulerRuntime({
    getRoutingConfig: () => routing,
    getVms: () => [],
    client: { isStandby: true, stopped: true },
    telemetryIntervalMs: 0,
  })
  const defaultPools = new Map(runtime.buildConfigSnapshot().pools.map((p) => [p.id, p]))
  const claudeDef = defaultPools.get(VIRTUAL_POOL_IDS.claude)
  assert.equal(claudeDef.unbound_idle_first_window_seconds, 300)
  assert.equal(claudeDef.session_busy_wait_ms, 5_000)
  assert.equal(claudeDef.session_overflow_policy, 'wait_then_spill')
  assert.equal(defaultPools.get(VIRTUAL_POOL_IDS.codex).unbound_idle_first_window_seconds, 0)
  assert.equal(defaultPools.get(VIRTUAL_POOL_IDS.gemini).unbound_idle_first_window_seconds, 0)
  assert.equal(defaultPools.get(VIRTUAL_POOL_IDS.api).unbound_idle_first_window_seconds, 0)

  routing = {
    pool: { sticky_wait_timeout_ms: 45_000, unbound_idle_first_window_seconds: 0 },
    sticky: { enabled: true },
  }
  const customClaude = new Map(runtime.buildConfigSnapshot().pools.map((p) => [p.id, p])).get(VIRTUAL_POOL_IDS.claude)
  assert.equal(customClaude.unbound_idle_first_window_seconds, 0)
  assert.equal(customClaude.session_busy_wait_ms, 30_000)
  assert.equal(customClaude.session_overflow_policy, 'wait_then_spill')
})

test('PoolScheduler.seatSnapshot and snapshot sum claude_queue_depth across all anthropic pools', () => {
  const pool = new PoolScheduler({ config: { queue_max: 64 } })
  const live = {
    nodes: [],
    global_queue_depth: 11,
    queue_max: 64,
    pools: [
      { pool_id: 'default-anthropic', main_pool: 'anthropic', queue_depth: 2 },
      { pool_id: 'vip-claude', main_pool: 'anthropic', queue_depth: 5 },
      { pool_id: 'codex-main', main_pool: 'openai', queue_depth: 4 },
    ],
    main_pools: { anthropic: { queue_depth: 2 }, openai: { queue_depth: 4 } },
  }
  const seat = pool.seatSnapshot(live)
  assert.equal(seat.claude_queue_depth, 7)
  const snap = pool.snapshot(live)
  assert.equal(snap.pool_queue.claude_queue_depth, 7)
})
