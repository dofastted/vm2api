/**
 * Refs #1874 — Codex quota soft limits + temp_unschedulable in scheduler config/telemetry (M3).
 */
import assert from 'node:assert/strict'
import test from 'node:test'
import { OPENAI_QUOTA_DEFAULTS } from '../../src/lib/pool/openai-quota-policy.mjs'
import { readVmTempPark } from '../../src/lib/oauth/oauth-credentials.mjs'
import { createSchedulerRuntime } from '../../src/lib/scheduler/scheduler-runtime.mjs'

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
