/**
 * Refs #1874 — Codex quota soft limits + temp_unschedulable in scheduler config/telemetry (M3).
 */
import assert from 'node:assert/strict'
import test from 'node:test'
import { OPENAI_QUOTA_DEFAULTS } from '../../src/lib/pool/openai-quota-policy.mjs'
import { readVmTempPark } from '../../src/lib/oauth/oauth-credentials.mjs'
import {
  createSchedulerRuntime,
  resolveRustDataplaneOwnedPlatforms,
} from '../../src/lib/scheduler/scheduler-runtime.mjs'

function makeRuntime(overrides = {}) {
  const routing = {
    pool: {},
    concurrency: {},
    codex: {
      quota: { ...OPENAI_QUOTA_DEFAULTS, limit_5h: 0.85, limit_7d: 0.9 },
    },
    ...(overrides.routing || {}),
  }
  const vms = overrides.vms ?? [
    {
      id: 'codex-a',
      platform: 'openai',
      status: 'running',
      has_token: true,
      utilization_5h: 0.5,
      utilization_7d: 0.4,
    },
    {
      id: 'codex-parked',
      platform: 'openai',
      status: 'running',
      has_token: true,
      temp_unschedulable_until: new Date(Date.now() + 120_000).toISOString(),
      temp_unschedulable_reason: 'quota_5h_local',
    },
  ]
  const runtime = createSchedulerRuntime({
    cfg: { paths: { project: '' } },
    getRoutingConfig: () => routing,
    getVms: () => vms,
    accountQuota: {},
    client: { isStandby: true, stopped: true },
    telemetryIntervalMs: 0,
    ...overrides.runtimeOpts,
  })
  return { runtime, routing, vms }
}

test('buildConfigSnapshot carries codex_quota limits, suppresses legacy soft quota temp parks, and keeps non-quota temp parks', () => {
  const { runtime, vms } = makeRuntime()
  vms.push({
    id: 'codex-hard-parked',
    platform: 'openai',
    status: 'running',
    has_token: true,
    temp_unschedulable_until: new Date(Date.now() + 120_000).toISOString(),
    temp_unschedulable_reason: 'proxy_cooldown',
  })
  const snap = runtime.buildConfigSnapshot({ configVersion: 7 })
  assert.equal(snap.config_version, 7)
  assert.deepEqual(snap.codex_quota, { limit_5h: 0.85, limit_7d: 0.9 })

  const softQuotaParked = snap.nodes.find((n) => n.node_id === 'codex-parked')
  assert.ok(softQuotaParked)
  assert.equal(softQuotaParked.temp_unschedulable_until_ms, undefined)
  assert.equal(softQuotaParked.temp_unschedulable_reason, undefined)

  const hardParked = snap.nodes.find((n) => n.node_id === 'codex-hard-parked')
  assert.ok(hardParked)
  assert.ok(hardParked.temp_unschedulable_until_ms > Date.now())
  assert.equal(hardParked.temp_unschedulable_reason, 'proxy_cooldown')

  const healthy = snap.nodes.find((n) => n.node_id === 'codex-a')
  assert.ok(healthy)
  assert.equal(healthy.temp_unschedulable_until_ms, undefined)
})

test('buildConfigSnapshot fail-closed: invalid routing quota normalizes to policy defaults', () => {
  const { runtime } = makeRuntime({
    routing: {
      codex: { quota: { limit_5h: 'not-a-number', limit_7d: OPENAI_QUOTA_DEFAULTS.limit_7d } },
    },
  })
  const snap = runtime.buildConfigSnapshot()
  assert.equal(snap.codex_quota.limit_5h, OPENAI_QUOTA_DEFAULTS.limit_5h)
  assert.equal(snap.codex_quota.limit_7d, OPENAI_QUOTA_DEFAULTS.limit_7d)
})

test('buildTelemetryBatch keeps soft quota codex schedulable=true (until=0) while non-quota temp parks remain schedulable=false', () => {
  const now = Date.now()
  const { runtime, vms } = makeRuntime()
  vms.push({
    id: 'codex-hard-parked',
    platform: 'openai',
    status: 'running',
    has_token: true,
    temp_unschedulable_until: new Date(now + 120_000).toISOString(),
    temp_unschedulable_reason: 'proxy_cooldown',
  })
  const batch = runtime.buildTelemetryBatch({ now })
  const softParked = batch.find((u) => u.node_key === 'codex_vm:codex-parked')
  assert.ok(softParked)
  assert.equal(softParked.schedulable, true)
  assert.equal(softParked.temp_unschedulable_reason, null)
  assert.equal(softParked.temp_unschedulable_until_ms, 0)

  const hardParked = batch.find((u) => u.node_key === 'codex_vm:codex-hard-parked')
  assert.ok(hardParked)
  assert.equal(hardParked.schedulable, false)
  assert.equal(hardParked.temp_unschedulable_reason, 'proxy_cooldown')
  assert.ok(hardParked.temp_unschedulable_until_ms > now)

  const ok = batch.find((u) => u.node_key === 'codex_vm:codex-a')
  assert.ok(ok)
  assert.equal(ok.schedulable, true)
  assert.equal(ok.temp_unschedulable_until_ms, 0)
})

test('buildTelemetryBatch after manual restriction clear sends until=0 for Rust clear (no snapshot fallback)', () => {
  const now = Date.now()
  const cleared = {
    id: 'codex-cleared',
    platform: 'openai',
    status: 'running',
    has_token: true,
    schedulable: true,
  }
  const { runtime } = makeRuntime({ vms: [cleared] })
  const update = runtime.buildTelemetryBatch({ now }).find((u) => u.node_key === 'codex_vm:codex-cleared')
  assert.ok(update)
  assert.equal(update.schedulable, true)
  assert.equal(update.temp_unschedulable_until_ms, 0)
  assert.equal(update.temp_unschedulable_reason, null)
})

test('cleared VM with stale snapshot-style fields absent still emits until=0 every batch', () => {
  const now = Date.now()
  const clearedAfterPark = {
    id: 'codex-early-clear',
    platform: 'openai',
    status: 'running',
    has_token: true,
    schedulable: true,
  }
  const { runtime, vms } = makeRuntime({ vms: [clearedAfterPark] })
  const snap = runtime.buildConfigSnapshot()
  assert.equal(snap.nodes[0].temp_unschedulable_until_ms, undefined)
  vms[0].temp_unschedulable_until = new Date(now + 600_000).toISOString()
  vms[0].temp_unschedulable_reason = 'proxy_cooldown'
  const snapStale = runtime.buildConfigSnapshot()
  assert.ok(snapStale.nodes[0].temp_unschedulable_until_ms > now)
  delete vms[0].temp_unschedulable_until
  delete vms[0].temp_unschedulable_reason
  delete vms[0].claude
  const update = runtime.buildTelemetryBatch({ now }).find((u) => u.node_key === 'codex_vm:codex-early-clear')
  assert.equal(update.schedulable, true)
  assert.equal(update.temp_unschedulable_until_ms, 0)
  assert.equal(update.temp_unschedulable_reason, null)
})

test('SchedulerRuntime overlays byCodexRuntimeByVmId snapshot and enqueueCodexVmTelemetry emits immediate park update', () => {
  const now = Date.now()
  const enqueued = []
  const staticVm = {
    id: 'codex-live',
    platform: 'openai',
    status: 'running',
    has_token: true,
    schedulable: true,
  }
  const { runtime } = makeRuntime({
    vms: [staticVm],
    runtimeOpts: {
      client: {
        isStandby: false,
        stopped: false,
        enqueueTelemetry(items) {
          enqueued.push(...items)
        },
      },
    },
  })
  const runtimeRecord = {
    vm_id: 'codex-live',
    plan_type: 'pro',
    extra: {
      codex_5h_used_percent: 96,
      codex_7d_used_percent: 55,
      codex_limited_until: new Date(now + 180_000).toISOString(),
    },
    used_5h_pct: 96,
    used_7d_pct: 55,
    limited_until_ms: now + 180_000,
    temp_unschedulable_until_ms: now + 180_000,
    temp_unschedulable_reason: 'quota_5h_local',
    usage_updated_at: new Date(now).toISOString(),
    updated_at: new Date(now).toISOString(),
  }
  const batch = runtime.buildTelemetryBatch({
    now,
    snapshot: {
      byAccountId: new Map(),
      byVmId: new Map(),
      accountIdByVmId: new Map(),
      byCodexRuntimeByVmId: new Map([['codex-live', runtimeRecord]]),
      authoritative: true,
    },
  })
  const update = batch.find((u) => u.node_key === 'codex_vm:codex-live')
  assert.ok(update)
  assert.equal(
    update.schedulable,
    true,
    'Codex soft quota is evaluated by Rust from raw utilization, never schedulable=false',
  )
  assert.equal(update.quota_util_5h_pct, 96)
  assert.equal(update.quota_util_7d_pct, 55)
  assert.equal(update.temp_unschedulable_reason, null)
  assert.equal(update.temp_unschedulable_until_ms, 0)

  const pushed = runtime.enqueueCodexVmTelemetry(
    {
      ...staticVm,
      temp_unschedulable_until: now + 60_000,
      temp_unschedulable_reason: 'quota_5h_local',
      utilization_5h: 0.96,
      utilization_7d: 0.55,
    },
    { now },
  )
  assert.equal(pushed.node_key, 'codex_vm:codex-live')
  assert.equal(pushed.schedulable, true)
  assert.equal(enqueued.length, 1)
  assert.equal(enqueued[0].temp_unschedulable_until_ms, 0)
  assert.equal(enqueued[0].quota_util_5h_pct, 96)
})

test('scheduler-runtime uses readVmTempPark SSOT on legacy skewed expired top-level + active claude park (m1)', () => {
  const now = Date.now()
  const activeClaudeUntil = now + 180_000
  const skewedVm = {
    id: 'claude-skewed',
    platform: 'claude',
    status: 'running',
    schedulable: true,
    temp_unschedulable_until: now - 60_000,
    temp_unschedulable_reason: 'quota_5h',
    claude: {
      has_access: true,
      has_refresh: true,
      temp_unschedulable_until: activeClaudeUntil,
      temp_unschedulable_reason: 'authentication_failed_after_refresh',
    },
  }
  const ssot = readVmTempPark(skewedVm, { now })
  assert.deepEqual(ssot, {
    until: activeClaudeUntil,
    reason: 'authentication_failed_after_refresh',
    active: true,
  })

  const { runtime } = makeRuntime({ vms: [skewedVm] })
  const snap = runtime.buildConfigSnapshot()
  const nodeCfg = snap.nodes.find((n) => n.node_id === 'claude-skewed')
  assert.ok(nodeCfg)
  assert.equal(nodeCfg.temp_unschedulable_until_ms, activeClaudeUntil)
  assert.equal(nodeCfg.temp_unschedulable_reason, 'authentication_failed_after_refresh')

  const update = runtime.buildTelemetryBatch({ now }).find((u) => u.node_key === 'claude_vm:claude-skewed')
  assert.ok(update)
  assert.equal(update.schedulable, false)
  assert.equal(update.unschedulable_reason, 'authentication_failed_after_refresh')
  assert.equal(update.temp_unschedulable_until_ms, activeClaudeUntil)
  assert.equal(update.temp_unschedulable_reason, 'authentication_failed_after_refresh')

  // Once both mirrors expire, telemetry still emits explicit 0 / null for Rust double_option clear semantics
  const afterExpiry = runtime
    .buildTelemetryBatch({ now: activeClaudeUntil + 1_000 })
    .find((u) => u.node_key === 'claude_vm:claude-skewed')
  assert.ok(afterExpiry)
  assert.equal(afterExpiry.schedulable, true)
  assert.equal(afterExpiry.temp_unschedulable_until_ms, 0)
  assert.equal(afterExpiry.temp_unschedulable_reason, null)
})

test('syncConfigNow does not bump configVersion when syncConfig fails or while in flight', async () => {
  const seen = []
  let releaseSecond
  let call = 0
  const client = {
    stopped: false,
    isStandby: false,
    controllerEpoch: 'ep-1',
    async syncConfig(payload) {
      call += 1
      seen.push(payload.config_version)
      if (call === 1) return { applied: true, config_version: payload.config_version }
      if (call === 2) {
        await new Promise((resolve) => {
          releaseSecond = resolve
        })
        throw new Error('simulated sidecar timeout')
      }
      return { applied: true, config_version: payload.config_version }
    },
  }
  const { runtime } = makeRuntime({ runtimeOpts: { client } })
  assert.equal(runtime.configVersion, 0)

  const r1 = await runtime.syncConfigNow('initial')
  assert.equal(r1.applied, true)
  assert.equal(runtime.configVersion, 1)

  const p2 = runtime.syncConfigNow('panel_update')
  await new Promise((r) => setTimeout(r, 10))
  assert.equal(runtime.configVersion, 1)

  releaseSecond()
  await assert.rejects(p2, /simulated sidecar timeout/)
  assert.equal(runtime.configVersion, 1)

  const r3 = await runtime.syncConfigNow('retry')
  assert.equal(r3.applied, true)
  assert.equal(runtime.configVersion, 2)
  assert.deepEqual(seen, [1, 2, 2])
})

test('syncConfigNow catches up and retries once when sidecar reports applied=false at higher/equal version', async () => {
  const seen = []
  let sidecarVersion = 0
  const client = {
    stopped: false,
    isStandby: false,
    controllerEpoch: 'ep-1',
    async syncConfig(payload) {
      seen.push(payload.config_version)
      if (seen.length === 1) {
        sidecarVersion = 3
        return { applied: false, config_version: sidecarVersion }
      }
      if (payload.config_version <= sidecarVersion) {
        return { applied: false, config_version: sidecarVersion }
      }
      sidecarVersion = payload.config_version
      return { applied: true, config_version: sidecarVersion }
    },
  }
  const { runtime } = makeRuntime({ runtimeOpts: { client } })
  const res = await runtime.syncConfigNow('drift_recovery')
  assert.equal(res.applied, true)
  assert.equal(res.config_version, 4)
  assert.equal(runtime.configVersion, 4)
  assert.deepEqual(seen, [1, 4])
})

test('P1-4: demoteToStandby stops telemetry loop and promoteToLeader restarts with fresh push', async (t) => {
  const pushes = []
  let standby = false
  const fakeClient = {
    stopped: false,
    get isStandby() {
      return standby
    },
    async start() {
      return { ok: true }
    },
    async promoteToLeader() {
      standby = false
    },
    demoteToStandby() {
      standby = true
    },
    async liveSnapshot() {
      return { nodes: {} }
    },
    async pushTelemetry(payload) {
      pushes.push(payload)
      return { ok: true, updated: Array.isArray(payload) ? payload.length : payload?.nodes?.length || 0 }
    },
    async drainAll() {
      return { batches: 0, remaining: 0 }
    },
  }
  const vms = [{ id: 'vm-demote-1', status: 'running', schedulable: true, claude: { account_tier: 'pro' } }]
  const runtime = createSchedulerRuntime({
    client: fakeClient,
    getDb: () => null,
    getVms: () => vms,
    getRoutingConfig: () => ({}),
    telemetryIntervalMs: 25,
    telemetryFullHeartbeatMs: 20,
  })
  t.after(async () => {
    await runtime.shutdown({ drain: false, stopProcess: false })
  })

  await runtime.start({ startLoops: true })
  // Keep a ref'd timer while waiting on the unref'd telemetry interval (Node 22 test runner safety).
  await new Promise((resolve) => setTimeout(resolve, 75))
  assert.ok(pushes.length >= 1, 'leader telemetry loop should push before demotion')

  runtime.demoteToStandby()
  const countAfterDemote = pushes.length
  await new Promise((resolve) => setTimeout(resolve, 90))
  assert.equal(pushes.length, countAfterDemote, 'demoteToStandby must stop the periodic telemetry timer')

  // Promote back to leader: baseline was cleared so next tick pushes fresh full state.
  await runtime.promoteToLeader({ rebootstrap: false, startDrain: false })
  await new Promise((resolve) => setTimeout(resolve, 75))
  assert.ok(pushes.length > countAfterDemote, 'promoteToLeader must restart telemetry loop')
})

test('P1-4: resolveRustDataplaneOwnedPlatforms & buildTelemetryBatch omitDynamicQuota across all platforms', () => {
  assert.deepEqual(resolveRustDataplaneOwnedPlatforms({ KIN_GATEWAY_EMBEDDED: '0', KIN_RUST_DATAPLANE_MODE: 'all' }), {
    anthropic: false,
    codex: false,
    gemini: false,
    api: false,
  })
  assert.deepEqual(
    resolveRustDataplaneOwnedPlatforms({ KIN_GATEWAY_EMBEDDED: '1', KIN_RUST_DATAPLANE_MODE: 'anthropic' }),
    { anthropic: true, codex: false, gemini: false, api: true },
  )
  assert.deepEqual(resolveRustDataplaneOwnedPlatforms({ KIN_GATEWAY_EMBEDDED: '1', KIN_RUST_DATAPLANE_MODE: 'all' }), {
    anthropic: true,
    codex: true,
    gemini: true,
    api: true,
  })
  assert.deepEqual(
    resolveRustDataplaneOwnedPlatforms({
      KIN_GATEWAY_EMBEDDED: '1',
      KIN_RUST_DATAPLANE_MODE: 'anthropic',
      KIN_RUST_DATAPLANE_PLATFORMS: 'codex,gemini,api_direct',
    }),
    { anthropic: false, codex: true, gemini: true, api: true },
  )

  const vms = [
    {
      id: 'vm-claude-1',
      status: 'running',
      schedulable: true,
      claude: { account_uuid: 'acc-c1', account_tier: 'pro' },
    },
    {
      id: 'vm-codex-1',
      status: 'running',
      schedulable: true,
      kind: 'codex',
      codex: {
        plan_type: 'plus',
        usage: {
          quota: {
            utilization_5h: 0.42,
            utilization_7d: 0.15,
            reset_5h: '2026-12-08T00:00:00Z',
            reset_7d: '2026-12-14T00:00:00Z',
          },
        },
      },
    },
  ]
  const geminiEnvs = [
    {
      id: 'gem-1',
      schedulable: true,
      models_discovered: true,
      runtime_max_concurrency: 4,
      kernel_busy: true,
      models: ['gemini-2.5-pro'],
      account: {
        quota: { remaining_fraction: 0.3, reset_at: '2099-01-01T00:00:00Z' },
      },
    },
  ]
  const endpoints = [
    {
      id: 'ep-1',
      enabled: true,
      healthy: true,
      models: ['claude-sonnet-4-6'],
      quota_util_5h_pct: 55,
    },
  ]
  const runtime = createSchedulerRuntime({
    client: { stopped: false, isStandby: false },
    getDb: () => null,
    getVms: () => vms,
    getRoutingConfig: () => ({}),
    accountQuota: {
      snapshot: () => ({
        accounts: [
          {
            account_id: 'acc-c1',
            vm_id: 'vm-claude-1',
            unified: {
              '5h': { utilization: 0.5, reset: new Date(Date.now() + 3_600_000).toISOString(), status: 'allowed' },
              '7d': { utilization: 0.2, reset: new Date(Date.now() + 72 * 3_600_000).toISOString(), status: 'allowed' },
              headers: {
                '5h': { utilization: 0.5, reset: new Date(Date.now() + 3_600_000).toISOString(), status: 'allowed' },
              },
            },
          },
        ],
      }),
    },
    geminiScheduler: { listEnvironments: () => geminiEnvs },
    apiEndpointStore: { listRaw: () => endpoints },
    telemetryIntervalMs: 0,
  })

  const prevEmbedded = process.env.KIN_GATEWAY_EMBEDDED
  const prevMode = process.env.KIN_RUST_DATAPLANE_MODE
  const prevPlatforms = process.env.KIN_RUST_DATAPLANE_PLATFORMS
  try {
    process.env.KIN_GATEWAY_EMBEDDED = '1'
    process.env.KIN_RUST_DATAPLANE_MODE = 'all'
    delete process.env.KIN_RUST_DATAPLANE_PLATFORMS

    const allBatch = runtime.buildTelemetryBatch()
    const cAll = allBatch.find((u) => u.node_key === 'claude_vm:vm-claude-1')
    const xAll = allBatch.find((u) => u.node_key === 'codex_vm:vm-codex-1')
    const gAll = allBatch.find((u) => u.node_key === 'gemini_env:gem-1')
    const eAll = allBatch.find((u) => u.node_key === 'api_endpoint:ep-1')

    assert.equal(cAll.quota_util_5h_pct, undefined)
    assert.equal(cAll.new_sessions_blocked, undefined)
    assert.equal(xAll.quota_util_5h_pct, undefined)
    assert.equal(xAll.new_sessions_blocked, undefined)
    assert.equal(gAll.quota_util_5h_pct, undefined)
    assert.equal(gAll.kernel_busy, undefined)
    assert.equal(gAll.model_group_quotas, undefined)
    assert.equal(eAll.quota_util_5h_pct, undefined)

    // Partial cutover: only codex & gemini owned by Rust -> claude keeps dynamic quota, codex & gemini omit it.
    process.env.KIN_RUST_DATAPLANE_PLATFORMS = 'codex,gemini'
    const partialBatch = runtime.buildTelemetryBatch()
    const cPart = partialBatch.find((u) => u.node_key === 'claude_vm:vm-claude-1')
    const xPart = partialBatch.find((u) => u.node_key === 'codex_vm:vm-codex-1')
    const gPart = partialBatch.find((u) => u.node_key === 'gemini_env:gem-1')
    assert.equal(cPart.quota_util_5h_pct, 50)
    assert.equal(xPart.quota_util_5h_pct, undefined)
    assert.equal(gPart.quota_util_5h_pct, undefined)
    assert.equal(gPart.kernel_busy, undefined)
  } finally {
    if (prevEmbedded === undefined) delete process.env.KIN_GATEWAY_EMBEDDED
    else process.env.KIN_GATEWAY_EMBEDDED = prevEmbedded
    if (prevMode === undefined) delete process.env.KIN_RUST_DATAPLANE_MODE
    else process.env.KIN_RUST_DATAPLANE_MODE = prevMode
    if (prevPlatforms === undefined) delete process.env.KIN_RUST_DATAPLANE_PLATFORMS
    else process.env.KIN_RUST_DATAPLANE_PLATFORMS = prevPlatforms
  }
})

test('P1-4: periodic telemetry diff skips unchanged ticks, preserves null clears/removals/heartbeats, and throttles auto-tier checks', async (t) => {
  const pushes = []
  let liveSnapshotCalls = 0
  let syncConfigCalls = 0
  const fakeClient = {
    stopped: false,
    isStandby: false,
    async start() {
      return { ok: true }
    },
    async liveSnapshot() {
      liveSnapshotCalls += 1
      return { ok: true, nodes: [] }
    },
    async pushTelemetry(payload) {
      const nodes = Array.isArray(payload) ? payload : payload?.nodes || []
      pushes.push(nodes.map((n) => ({ ...n })))
      return { ok: true, updated: nodes.length }
    },
    async syncConfig({ config_version }) {
      syncConfigCalls += 1
      return { ok: true, applied: true, config_version }
    },
    async drainAll() {
      return { batches: 0, remaining: 0 }
    },
  }

  let vms = [
    {
      id: 'vm-a',
      status: 'running',
      schedulable: true,
      temp_unschedulable_until: Date.now() + 60_000,
      temp_unschedulable_reason: 'rate_limit',
      claude: { account_tier: 'pro' },
    },
    {
      id: 'vm-b',
      status: 'running',
      schedulable: true,
      claude: { account_tier: 'pro' },
    },
  ]

  const runtime = createSchedulerRuntime({
    client: fakeClient,
    getDb: () => null,
    getVms: () => vms,
    getRoutingConfig: () => ({}),
    telemetryIntervalMs: 0,
    telemetryFullHeartbeatMs: 60,
    autoTierCheckIntervalMs: 120,
  })
  t.after(async () => {
    await runtime.shutdown({ drain: false, stopProcess: false })
  })

  await runtime.start({ startLoops: false })

  // Prime liveSnapshotCache so we can assert unchanged diff ticks do NOT invalidate it.
  await runtime.fetchLiveSnapshot({ force: true })
  assert.equal(liveSnapshotCalls, 1)

  // 1st periodic diff tick: full initial push (2 nodes), invalidates live snapshot.
  const r1 = await runtime.pushTelemetryNow(null, { diff: true })
  assert.equal(r1.ok, true)
  assert.equal(pushes.length, 1)
  assert.equal(pushes[0].length, 2)

  await runtime.fetchLiveSnapshot()
  assert.equal(liveSnapshotCalls, 2)

  // 2nd periodic diff tick (unchanged): skipped, zero pushTelemetry RPC, liveSnapshotCache stays warm!
  const r2 = await runtime.pushTelemetryNow(null, { diff: true })
  assert.equal(r2.skipped, 'unchanged')
  assert.equal(pushes.length, 1)
  await runtime.fetchLiveSnapshot()
  assert.equal(liveSnapshotCalls, 2, 'unchanged diff tick must not invalidate liveSnapshotCache')

  // Explicit null clear transition on vm-a MUST NOT be swallowed, and only vm-a is pushed.
  vms[0].temp_unschedulable_until = 0
  vms[0].temp_unschedulable_reason = null
  const r3 = await runtime.pushTelemetryNow(null, { diff: true })
  assert.equal(r3.ok, true)
  assert.equal(pushes.length, 2)
  assert.equal(pushes[1].length, 1)
  assert.equal(pushes[1][0].node_key, 'claude_vm:vm-a')
  assert.equal(pushes[1][0].temp_unschedulable_until_ms, 0)
  assert.equal(pushes[1][0].temp_unschedulable_reason, null)

  // Explicit non-diff pushTelemetryNow() ALWAYS pushes even when unchanged.
  const rManual = await runtime.pushTelemetryNow()
  assert.equal(rManual.ok, true)
  assert.equal(pushes.length, 3)
  assert.equal(pushes[2].length, 2)

  // Node removal triggers a full push.
  vms = [vms[0]]
  const rRemoved = await runtime.pushTelemetryNow(null, { diff: true })
  assert.equal(rRemoved.ok, true)
  assert.equal(pushes.length, 4)
  assert.equal(pushes[3].length, 1)

  // Full heartbeat after telemetryFullHeartbeatMs pushes even when unchanged.
  await new Promise((resolve) => setTimeout(resolve, 75))
  const rHeartbeat = await runtime.pushTelemetryNow(null, { diff: true })
  assert.equal(rHeartbeat.ok, true)
  assert.equal(pushes.length, 5)
  assert.equal(pushes[4].length, 1)

  // Auto-tier signature check throttling on periodic ticks vs rollover detection after interval elapses.
  vms[0].unified = { official: { '7d': { reset: new Date(Date.now() + 6 * 24 * 3600_000).toISOString() } } }
  await runtime.syncConfigNow('seed_auto_tier')
  const baseSyncs = syncConfigCalls
  vms[0].unified = { official: { '7d': { reset: new Date(Date.now() + 2 * 3600_000).toISOString() } } }
  await runtime.pushTelemetryNow(null, { diff: true })
  assert.equal(syncConfigCalls, baseSyncs, 'periodic diff tick within autoTierCheckIntervalMs skips auto-tier resync')
  await new Promise((resolve) => setTimeout(resolve, 135))
  await runtime.pushTelemetryNow(null, { diff: true })
  await new Promise((resolve) => setTimeout(resolve, 15))
  assert.ok(syncConfigCalls > baseSyncs, 'auto-tier rollover resyncs once throttle interval elapses')
})

test('P1-4: telemetry loop re-entrancy guard prevents overlapping slow pushTelemetry calls', async (t) => {
  let inFlight = 0
  let peakInFlight = 0
  let totalCalls = 0
  const fakeClient = {
    stopped: false,
    isStandby: false,
    async start() {
      return { ok: true }
    },
    async liveSnapshot() {
      return { nodes: {} }
    },
    async pushTelemetry() {
      inFlight += 1
      totalCalls += 1
      peakInFlight = Math.max(peakInFlight, inFlight)
      try {
        await new Promise((resolve) => setTimeout(resolve, 60))
        return { ok: true, updated: 1 }
      } finally {
        inFlight -= 1
      }
    },
    async drainAll() {
      return { batches: 0, remaining: 0 }
    },
  }
  const runtime = createSchedulerRuntime({
    client: fakeClient,
    getDb: () => null,
    getVms: () => [{ id: 'vm-slow', status: 'running', schedulable: true, claude: { account_tier: 'pro' } }],
    getRoutingConfig: () => ({}),
    telemetryIntervalMs: 15,
    telemetryFullHeartbeatMs: 1,
  })
  t.after(async () => {
    await runtime.shutdown({ drain: false, stopProcess: false })
  })

  await runtime.start({ startLoops: true })
  await new Promise((resolve) => setTimeout(resolve, 160))
  assert.ok(totalCalls >= 2, `expected >= 2 serialized pushes, got ${totalCalls}`)
  assert.equal(peakInFlight, 1, `telemetry loop must never overlap slow pushes (peak=${peakInFlight})`)
})

test('#3573 R2: promoteToLeader timeout still starts telemetry loop and auto-retries promoteToLeader', async (t) => {
  let standby = true
  let promoteCalls = 0
  const pushes = []
  const fakeClient = {
    stopped: false,
    get isStandby() {
      return standby
    },
    async start() {
      return { ok: true }
    },
    async promoteToLeader() {
      standby = false
      promoteCalls += 1
      if (promoteCalls === 1) {
        throw new Error('scheduler request timeout after 3000ms')
      }
    },
    async liveSnapshot() {
      return { nodes: [] }
    },
    async pushTelemetry(payload) {
      pushes.push(payload)
      return { ok: true, updated: Array.isArray(payload) ? payload.length : payload?.nodes?.length || 0 }
    },
  }
  const runtime = createSchedulerRuntime({
    client: fakeClient,
    getDb: () => null,
    getVms: () => [{ id: 'vm-bg-1', status: 'running', schedulable: true, claude: { account_tier: 'pro' } }],
    getRoutingConfig: () => ({}),
    telemetryIntervalMs: 20,
    telemetryFullHeartbeatMs: 10,
  })
  t.after(async () => {
    await runtime.shutdown({ drain: false, stopProcess: false })
  })

  await runtime.start({ startLoops: false })
  await assert.rejects(
    () => runtime.promoteToLeader({ rebootstrap: true, startDrain: true }),
    /scheduler request timeout after 3000ms/,
  )
  assert.equal(runtime.needsConfigReconcile(), true)

  await new Promise((resolve) => setTimeout(resolve, 85))
  assert.ok(promoteCalls >= 2, `expected telemetry loop to retry timed-out promoteToLeader, got ${promoteCalls}`)
  assert.equal(runtime.needsConfigReconcile(), false)
  assert.ok(pushes.length >= 1, 'telemetry loop must run even when initial promoteToLeader timed out')
})

test('#3573 R3: timed-out syncConfigNow marks config dirty even when node set is unchanged and retries on pushTelemetryNow', async (t) => {
  let failNextSync = false
  const syncedVersions = []
  const fakeClient = {
    stopped: false,
    isStandby: false,
    async start() {
      return { ok: true }
    },
    async syncConfig({ config_version, config_snapshot }) {
      if (failNextSync) {
        failNextSync = false
        throw new Error('scheduler request timeout after 3000ms')
      }
      syncedVersions.push({
        version: config_version,
        nodes: (config_snapshot.nodes || []).map((n) => n.node_key),
      })
      return { ok: true, applied: true, config_version }
    },
    async liveSnapshot() {
      return { nodes: [] }
    },
    async pushTelemetry(payload) {
      return { ok: true, updated: Array.isArray(payload) ? payload.length : payload?.nodes?.length || 0 }
    },
  }
  const runtime = createSchedulerRuntime({
    client: fakeClient,
    getDb: () => null,
    getVms: () => [],
    geminiScheduler: {
      listEnvironments: () => [{ id: 'gem-existing', enabled: true, schedulable: true, max_concurrency: 4 }],
    },
    getRoutingConfig: () => ({}),
    telemetryIntervalMs: 0,
  })
  t.after(async () => {
    await runtime.shutdown({ drain: false, stopProcess: false })
  })

  // Commit initial snapshot with gem-existing so committedNodeKeys already matches live batch (no node drift).
  await runtime.syncConfigNow('initial')
  assert.equal(runtime.hasCommittedNode('gemini_env:gem-existing'), true)
  assert.equal(runtime.needsConfigReconcile(), false)

  // Now a config sync times out (identical node set -> only #configSyncDirty can heal it).
  failNextSync = true
  await assert.rejects(() => runtime.syncConfigNow('gemini_startup_warm'), /timeout/)
  assert.equal(runtime.needsConfigReconcile(), true)

  await runtime.pushTelemetryNow()
  assert.equal(syncedVersions.length, 2, 'pushTelemetryNow must retry timed-out syncConfigNow via #configSyncDirty')
  assert.equal(runtime.needsConfigReconcile(), false)
})

test('#3573 R4: late-warming gemini_env nodes missing from committed snapshot auto-reconcile on pushTelemetryNow once', async (t) => {
  let geminiEnvs = []
  const syncedSnapshots = []
  const fakeClient = {
    stopped: false,
    isStandby: false,
    async start() {
      return { ok: true }
    },
    async syncConfig({ config_version, config_snapshot }) {
      syncedSnapshots.push((config_snapshot.nodes || []).map((n) => n.node_key))
      return { ok: true, applied: true, config_version }
    },
    async liveSnapshot() {
      return { nodes: [] }
    },
    async pushTelemetry(payload) {
      return { ok: true, updated: Array.isArray(payload) ? payload.length : payload?.nodes?.length || 0 }
    },
  }
  const runtime = createSchedulerRuntime({
    client: fakeClient,
    getDb: () => null,
    getVms: () => [{ id: 'vm-claude-1', status: 'running', schedulable: true, claude: { account_tier: 'pro' } }],
    geminiScheduler: {
      listEnvironments: () => geminiEnvs,
    },
    getRoutingConfig: () => ({}),
    telemetryIntervalMs: 0,
  })
  t.after(async () => {
    await runtime.shutdown({ drain: false, stopProcess: false })
  })

  // Simulate blue-green promotion succeeding while geminiEnvs is still [] (clean commit, #configSyncDirty=false).
  await runtime.syncConfigNow('promote')
  assert.deepEqual(syncedSnapshots, [['claude_vm:vm-claude-1']])
  assert.equal(runtime.hasCommittedNode('gemini_env:gem-late-1'), false)
  assert.equal(runtime.needsConfigReconcile(), false)

  // Gemini environments finish warming asynchronously without an explicit syncConfigNow reaching kin-scheduler.
  geminiEnvs = [{ id: 'gem-late-1', enabled: true, schedulable: true, max_concurrency: 5 }]
  runtime.invalidateGeminiEnvsCache()

  await runtime.pushTelemetryNow()
  assert.equal(syncedSnapshots.length, 2, 'missing gemini_env in committedNodeKeys must trigger syncConfigNow')
  assert.ok(syncedSnapshots[1].includes('gemini_env:gem-late-1'))
  assert.equal(runtime.hasCommittedNode('gemini_env:gem-late-1'), true)

  // Subsequent telemetry push must NOT re-trigger syncConfigNow once committedNodeKeys matches.
  await runtime.pushTelemetryNow()
  assert.equal(syncedSnapshots.length, 2)
})
