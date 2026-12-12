import assert from 'node:assert/strict'
import test from 'node:test'
import { openTestDatabase } from '../lib/pg-test-db.mjs'
import { AccountQuota } from '../../src/lib/pool/account-quota.mjs'
import { resolveCredentialScheduleLevel } from '../../src/lib/pool/credential-weight.mjs'
import { PoolScheduler } from '../../src/lib/pool/pool-scheduler.mjs'
import { mergeStickyConfig } from '../../src/lib/pool/sticky-router.mjs'
import {
  VIRTUAL_POOL_IDS,
  buildGeminiModelGroupQuotas,
  createSchedulerRuntime,
} from '../../src/lib/scheduler/scheduler-runtime.mjs'
import { syncCodexQuotaSchedule } from '../../src/lib/vm/vm-registry.mjs'

const NOW = Date.parse('2026-11-29T03:00:00Z')
const RESET = new Date(NOW + 3_600_000).toISOString()
const reading = (utilization, reset = RESET, status = 'allowed') => ({ utilization, reset, status })

function fixture({ quota = {}, override = null, tier = 'pro' } = {}) {
  const account = { account_id: 'quota-account', vm_id: 'quota-vm', unified: {} }
  const vm = {
    id: account.vm_id,
    status: 'running',
    schedulable: true,
    claude: { account_uuid: account.account_id, account_tier: tier },
    policy: { quota: override },
  }
  const routing = { quota: { block_on_5h: false, block_on_7d: false, ...quota } }
  const runtime = createSchedulerRuntime({
    cfg: { paths: { project: '' } },
    getDb: () => null,
    getVms: () => [vm],
    getRoutingConfig: () => routing,
    accountQuota: { snapshot: () => ({ accounts: [account] }) },
    telemetryIntervalMs: 0,
  })
  return {
    account,
    vm,
    routing,
    runtime,
    telemetry: () => runtime.buildTelemetryBatch({ now: NOW })[0],
    snapshot: () => runtime.buildConfigSnapshot({ configVersion: 1 }),
  }
}

test('Claude telemetry uses effective passive windows instead of retained official observations', () => {
  const { account, telemetry } = fixture()
  account.unified = {
    source: 'official-cc-usage',
    '5h': reading(1, '2026-11-23T12:00:00Z', 'rejected'),
    '7d': reading(0.84),
    headers: { '5h': reading(0), '7d': reading(0.6) },
  }
  const before = structuredClone(account)
  assert.equal(telemetry().quota_util_5h_pct, 0)
  assert.equal(telemetry().quota_util_7d_pct, 60)
  assert.deepEqual(account, before, 'building telemetry must not rewrite stored quota history')
})

test('Claude telemetry explicitly clears elapsed or missing header windows', () => {
  const { account, telemetry } = fixture()
  account.unified.headers = { '5h': reading(0.96), '7d': reading(0.98) }
  assert.equal(telemetry().quota_util_5h_pct, 96)
  account.unified.headers['5h'].reset = new Date(NOW - 1).toISOString()
  delete account.unified.headers['7d']
  assert.equal(telemetry().quota_util_5h_pct, 0)
  assert.equal(telemetry().quota_util_7d_pct, 0)
})

test('Claude Rust takeover: soft quota never sets schedulable=false; raw util + ConfigSnapshot.anthropic_quota + node quota_override flow to Rust', () => {
  const { account, vm, routing, telemetry, snapshot } = fixture()
  account.unified.headers = { '5h': reading(0.97), '7d': reading(0.95) }
  const t0 = telemetry()
  assert.equal(t0.schedulable, true)
  assert.equal(t0.unschedulable_reason, null)
  assert.equal(t0.quota_util_5h_pct, 97)
  assert.equal(t0.quota_util_7d_pct, 95)

  vm.policy.quota = { block_on_5h: true, limit_5h: 0.9 }
  const t1 = telemetry()
  assert.equal(t1.schedulable, true, 'soft quota safety is owned by Rust, not encoded as schedulable=false')
  assert.equal(t1.unschedulable_reason, null)
  assert.equal(t1.quota_override.block_on_5h, true)
  assert.equal(t1.quota_override.limit_5h, 0.9)

  routing.quota.block_on_5h = true
  vm.policy.quota = { block_on_5h: false, block_on_7d: true, limit_7d: 0.9 }
  const snap = snapshot()
  assert.equal(snap.anthropic_quota.quota.block_on_5h, true)
  assert.equal(snap.anthropic_quota.quota.block_on_7d, false)
  const node = snap.nodes.find((n) => n.node_key === 'claude_vm:quota-vm')
  assert.equal(node.plan_tier, 'pro')
  assert.equal(node.quota_override.block_on_5h, false)
  assert.equal(node.quota_override.block_on_7d, true)
  assert.equal(node.quota_override.limit_7d, 0.9)
})

// #2790: missing block_on_* keys default to on (`!== false`) in both AccountQuota and Rust ConfigSnapshot.anthropic_quota.
test('Claude ConfigSnapshot.anthropic_quota treats missing block_on_5h/7d keys as on, matching the panel', async (t) => {
  const { db, close } = await openTestDatabase({ prefix: 'sched_claude_quota' })
  t.after(async () => await close())
  const { account, routing, telemetry, snapshot } = fixture()
  delete routing.quota.block_on_5h
  delete routing.quota.block_on_7d
  account.unified.headers = { '5h': reading(0.97), '7d': reading(0.2) }
  const snap = snapshot()
  assert.equal(snap.anthropic_quota.quota.block_on_5h, true)
  assert.equal(snap.anthropic_quota.quota.block_on_7d, true)
  const quota = new AccountQuota({ db, config: routing })
  const verdict = quota.canAccept(account.account_id, { account: structuredClone(account), tier: 'pro', now: NOW })
  assert.equal(verdict.ok, false)
  assert.equal(verdict.reason, 'quota_5h_safety')
  assert.equal(telemetry().schedulable, true)
  assert.equal(telemetry().quota_util_5h_pct, 97)
  routing.quota.block_on_5h = false
  routing.quota.block_on_7d = false
  const snapOff = snapshot()
  assert.equal(snapOff.anthropic_quota.quota.block_on_5h, false, 'an explicit false still turns the gate off')
  assert.equal(snapOff.anthropic_quota.quota.block_on_7d, false)
})

test('Claude telemetry exports 100% on upstream rejected header window and clears after reset while ConfigSnapshot forwards overshoot & tiers', () => {
  const { account, routing, telemetry, snapshot } = fixture({ quota: { block_on_5h: true, gate_overshoot: 0.03 } })
  const snap = snapshot()
  assert.equal(snap.anthropic_quota.quota.gate_overshoot, 0.03)
  assert.ok(snap.anthropic_quota.tiers.pro)

  account.unified.headers = { '5h': reading(null, RESET, 'rejected'), '7d': reading(0.2) }
  const tRej = telemetry()
  assert.equal(tRej.schedulable, true)
  assert.equal(tRej.quota_util_5h_pct, 100)
  assert.equal(tRej.quota_reset_5h_at_ms, Date.parse(RESET))

  account.unified.headers['5h'].reset = new Date(NOW - 1).toISOString()
  const tExpired = telemetry()
  assert.equal(tExpired.schedulable, true)
  assert.equal(tExpired.quota_util_5h_pct, 0)
})

test('Claude telemetry & ConfigSnapshot read listVms quota_override summaries used by the production runtime', () => {
  const { account, vm, telemetry, snapshot } = fixture()
  account.unified.headers = { '5h': reading(0.7) }
  delete vm.policy
  vm.quota_override = { block_on_5h: true, limit_5h: 0.6 }
  assert.equal(telemetry().schedulable, true)
  assert.equal(telemetry().quota_override.limit_5h, 0.6)
  assert.equal(telemetry().quota_override.block_on_5h, true)
  assert.equal(snapshot().nodes[0].quota_override.limit_5h, 0.6)
  vm.quota_override = { block_on_5h: false }
  assert.equal(telemetry().quota_override.block_on_5h, false)
})

test('Claude telemetry forwards raw utilization and quota_override consistently across tier/override combinations without encoding schedulable=false', () => {
  for (const tier of ['pro', 'max']) {
    for (const enabled of [false, true, undefined]) {
      for (const utilization of [0, 0.65, 0.88, 0.9, 0.97, 1]) {
        for (const override of [null, { limit_5h: 0.6, block_on_5h: !enabled }]) {
          const { account, routing, telemetry, snapshot } = fixture({
            tier,
            quota: enabled === undefined ? {} : { block_on_5h: enabled, block_on_7d: enabled },
            override,
          })
          if (enabled === undefined) {
            delete routing.quota.block_on_5h
            delete routing.quota.block_on_7d
          }
          account.unified.headers = { '5h': reading(utilization), '7d': reading(0.2) }
          const update = telemetry()
          const snap = snapshot()
          assert.equal(update.schedulable, true, JSON.stringify({ tier, enabled, utilization, override }))
          assert.equal(update.unschedulable_reason, null)
          assert.equal(update.quota_util_5h_pct, Math.round(utilization * 100 * 100) / 100)
          assert.equal(update.plan_tier, tier === 'max' ? 'max_5x' : tier)
          assert.equal(snap.anthropic_quota.quota.block_on_5h, enabled !== false)
          if (override) {
            assert.equal(update.quota_override.limit_5h, override.limit_5h)
            assert.equal(update.quota_override.block_on_5h, override.block_on_5h)
          }
        }
      }
    }
  }
})

test('Rust takeover config & telemetry: Gemini model_group_quotas propagation/recovery, reset_priority=false, queue_wait_ms > 60s, sticky & codex cache_first, zero shadow writes', () => {
  const futureIso = new Date(NOW + 120_000).toISOString()
  const pastIso = new Date(NOW - 10_000).toISOString()

  // 1. buildGeminiModelGroupQuotas propagates `gemini` -> `gemini-argon-wtu` & per-model keys, and clears recovered keys
  const exhausted = buildGeminiModelGroupQuotas(
    {
      quota_groups: [{ windows: [{ id: 'gemini-5h', remaining_fraction: 0, reset_at: futureIso }] }],
      quotas: [{ model: 'gemini-4-hydrogen-low', remaining_fraction: 0.4, reset_at: futureIso }],
    },
    NOW,
    { models: ['gemini-4-hydrogen-low', 'gemini-4-hydrogen-high'] },
  )
  assert.equal(exhausted.gemini.exhausted, true)
  assert.equal(exhausted['gemini-argon-wtu'].exhausted, true)
  assert.equal(exhausted['gemini-4-hydrogen-low'].exhausted, true)
  assert.equal(exhausted['gemini-4-hydrogen-high'].exhausted, true)

  const recovered = buildGeminiModelGroupQuotas(
    {
      quota_groups: [{ windows: [{ id: 'gemini-5h', remaining_fraction: 0, reset_at: pastIso }] }],
      quotas: [],
    },
    NOW,
    { models: ['gemini-4-hydrogen-low'], prevKeys: Object.keys(exhausted) },
  )
  assert.equal(recovered.gemini.exhausted, false)
  assert.equal(recovered.gemini.remaining_fraction, 1)
  assert.equal(recovered['gemini-argon-wtu'].exhausted, false)
  assert.equal(recovered['gemini-4-hydrogen-high'].exhausted, false)

  // 2. ConfigSnapshot honors reset_priority=false, queue_wait_ms=120_000 (>60s), routing.sticky.enabled=false, codex cache_first, and Gemini weight/max_sessions
  const vmResetSoon = {
    id: 'vm-reset-1',
    status: 'running',
    schedulable: true,
    claude: { account_uuid: 'acc-reset-1', account_tier: 'max' },
    unified: { headers: { '7d': { reset: new Date(NOW + 6 * 3600_000).toISOString(), utilization: 0.1 } } },
  }
  const vmCodex = {
    id: 'vm-codex-1',
    platform: 'openai',
    status: 'running',
    schedulable: true,
    has_token: true,
    policy: { weight: 25 },
  }
  const gemEnv = {
    id: 'gem-w1',
    schedulable: true,
    weight: 42,
    models: ['gemini-4-hydrogen-high'],
    account: { quota_groups: [] },
  }
  const routing = {
    pool: {
      strategy: 'cache_first',
      reset_priority: false,
      fallback_wait_timeout_ms: 120_000,
      unbound_idle_first_window_seconds: 300,
    },
    sticky: { enabled: false, ttl_seconds: 900 },
    codex: { pool: { strategy: 'cache_first', queue_timeout_ms: 150_000 } },
    gemini: { pool: { strategy: 'cache_first', max_sessions_per_account: 20, queue_timeout_ms: 90_000 } },
  }
  assert.equal(
    resolveCredentialScheduleLevel({ vm: vmResetSoon, unified: vmResetSoon.unified, now: NOW, resetPriority: true })
      .level,
    7,
    'reset_priority=true must boost an auto slot resetting within 24h to tier 7',
  )
  assert.equal(
    resolveCredentialScheduleLevel({ vm: vmResetSoon, unified: vmResetSoon.unified, now: NOW, resetPriority: false })
      .level,
    1,
    'reset_priority=false must keep every auto slot flat at MIN_LEVEL=1',
  )
  const rt = createSchedulerRuntime({
    cfg: { paths: { project: '' } },
    getDb: () => null,
    getVms: () => [vmResetSoon, vmCodex],
    getRoutingConfig: () => routing,
    geminiScheduler: { listEnvironments: () => [gemEnv] },
    accountQuota: { snapshot: () => ({ accounts: [] }) },
    telemetryIntervalMs: 0,
  })
  const snap = rt.buildConfigSnapshot({ configVersion: 3 })
  const claudePool = snap.pools.find((p) => p.id === VIRTUAL_POOL_IDS.claude)
  const codexPool = snap.pools.find((p) => p.id === VIRTUAL_POOL_IDS.codex)
  const geminiPool = snap.pools.find((p) => p.id === VIRTUAL_POOL_IDS.gemini)
  assert.equal(claudePool.intra_tier_strategy, 'cache_first')
  assert.equal(claudePool.queue_wait_ms, 120_000)
  assert.equal(claudePool.session_sticky_enabled, false)
  assert.equal(claudePool.unbound_idle_first_window_seconds, 300)
  assert.equal(codexPool.intra_tier_strategy, 'cache_first')
  assert.equal(codexPool.queue_wait_ms, 150_000)
  assert.equal(codexPool.session_sticky_enabled, false)
  assert.equal(codexPool.unbound_idle_first_window_seconds, 0)
  assert.equal(geminiPool.intra_tier_strategy, 'cache_first')
  assert.equal(geminiPool.queue_wait_ms, 90_000)
  // Since #3729 the virtual Gemini pool inherits the global idle-first window (300 here) instead of a hard-coded 0.
  assert.equal(geminiPool.unbound_idle_first_window_seconds, 300)

  const claudeNode = snap.nodes.find((n) => n.node_key === 'claude_vm:vm-reset-1')
  const codexNode = snap.nodes.find((n) => n.node_key === 'codex_vm:vm-codex-1')
  const gemNode = snap.nodes.find((n) => n.node_key === 'gemini_env:gem-w1')
  assert.equal(claudeNode.auto_weight_tier ?? claudeNode.weight_tier, 1)
  assert.equal(claudeNode.sub_weight, 10)
  assert.equal(codexNode.sub_weight, 25)
  assert.equal(gemNode.sub_weight, 42)
  assert.equal(gemNode.capacity.max_sessions, 20)

  // 3. Zero shadow writes: PoolScheduler.markCooldown skips transient shadow writes when schedulerRuntime is attached
  let shadowWrites = 0
  const ps = new PoolScheduler({
    projectRoot: '',
    schedulerRuntime: { pushTelemetryNow: async () => ({ ok: true }) },
    accountRuntimeRepo: {
      upsertHealth: () => {
        shadowWrites += 1
      },
    },
  })
  ps.markCooldown('vm-reset-1', 60_000, 'rate_limited', { accountId: 'acc-reset-1' })
  assert.equal(shadowWrites, 0, 'transient cooldown must not dual-write shadow DB state when Rust runtime is active')

  // 4. syncCodexQuotaSchedule never writes shadow temp_unschedulable_* parks for quota exhaustion
  const codexVm = {
    id: 'codex-no-park',
    platform: 'openai',
    status: 'running',
    schedulable: true,
    utilization_5h: 0.99,
    codex_limited_until: futureIso,
  }
  const changed = syncCodexQuotaSchedule(codexVm, { now: NOW })
  assert.equal(changed.action, 'keep')
  assert.equal(codexVm.temp_unschedulable_until, undefined)
  assert.equal(codexVm.temp_unschedulable_reason, undefined)
})

test('virtual pools take their session TTL from sticky.session_ttl_seconds, fall back to ttl_seconds, and keep machine TTL separate (#2793)', () => {
  const build = (sticky) =>
    createSchedulerRuntime({
      cfg: { paths: { project: '' } },
      getDb: () => null,
      getVms: () => [],
      getRoutingConfig: () => ({ pool: {}, sticky }),
      accountQuota: { snapshot: () => ({ accounts: [] }) },
      telemetryIntervalMs: 0,
    }).buildConfigSnapshot({ configVersion: 1 })
  const virtualClaude = (snap) => snap.pools.find((p) => p.id === VIRTUAL_POOL_IDS.claude)

  const both = virtualClaude(
    build({ enabled: true, session_ttl_seconds: 1_800, ttl_seconds: 86_400, machine_ttl_seconds: 172_800 }),
  )
  assert.equal(both.session_ttl_seconds, 1_800)
  assert.equal(both.machine_ttl_seconds, 172_800)

  const legacyOnly = virtualClaude(build({ enabled: true, ttl_seconds: 5_400 }))
  assert.equal(legacyOnly.session_ttl_seconds, 5_400)
  assert.equal(legacyOnly.machine_ttl_seconds, 604_800)

  const neither = virtualClaude(build({ enabled: true }))
  assert.equal(neither.session_ttl_seconds, 86_400)
})

test('mergeStickyConfig prefers sticky.session_ttl_seconds over ttl_seconds and defaults to 24h (#2793)', () => {
  assert.equal(mergeStickyConfig({ sticky: { session_ttl_seconds: 1_800, ttl_seconds: 86_400 } }).ttl_seconds, 1_800)
  assert.equal(mergeStickyConfig({ sticky: { ttl_seconds: 5_400 } }).ttl_seconds, 5_400)
  assert.equal(mergeStickyConfig({ sticky: {} }).ttl_seconds, 86_400)
  assert.equal(mergeStickyConfig({}).ttl_seconds, 86_400)
  // 0 / 空值仍落回 24h，行为与旧实现一致。
  assert.equal(mergeStickyConfig({ sticky: { session_ttl_seconds: 0 } }).ttl_seconds, 86_400)
})

test('buildConfigSnapshot resolves auto_weight_tier from async PG snapshot, vm.reset_7d, and Codex quota', () => {
  const now = Date.now()
  const resetIn6hIso = new Date(now + 6 * 3_600_000).toISOString()
  const resetIn2dIso = new Date(now + 2 * 24 * 3_600_000 + 3_600_000).toISOString()

  const claudeFromSnap = {
    id: 'vm-claude-pg',
    account_uuid: 'acc-pg-1',
    status: 'running',
    schedulable: true,
    policy: {},
  }
  const claudeFromVmReset = {
    id: 'vm-claude-reset',
    status: 'running',
    schedulable: true,
    reset_7d: resetIn2dIso,
    policy: {},
  }
  const codexWithReset = {
    id: 'vm-codex-reset',
    platform: 'openai',
    status: 'running',
    schedulable: true,
    reset_7d: resetIn6hIso,
    policy: {},
  }
  const byAccountId = new Map([
    [
      'acc-pg-1',
      {
        account: {
          account_id: 'acc-pg-1',
          unified: {
            headers: {
              '7d': { utilization: 0.25, reset: resetIn6hIso, status: 'allowed' },
            },
          },
        },
      },
    ],
  ])

  const rt = createSchedulerRuntime({
    cfg: { paths: { project: '' } },
    getDb: () => null,
    getVms: () => [claudeFromSnap, claudeFromVmReset, codexWithReset],
    getRoutingConfig: () => ({
      pool: { reset_priority: true },
    }),
    // Empty sync L1 cache (simulates cold PG async startup)
    accountQuota: { snapshot: () => ({ accounts: [] }) },
    telemetryIntervalMs: 0,
  })

  const snap = rt.buildConfigSnapshot({
    configVersion: 11,
    snapshot: { authoritative: true, byAccountId },
  })
  const nPg = snap.nodes.find((n) => n.node_key === 'claude_vm:vm-claude-pg')
  const nVm = snap.nodes.find((n) => n.node_key === 'claude_vm:vm-claude-reset')
  const nCodex = snap.nodes.find((n) => n.node_key === 'codex_vm:vm-codex-reset')
  assert.equal(nPg.weight_tier_mode, 'auto7d_reset')
  assert.equal(nPg.auto_weight_tier, 7)
  assert.equal(nVm.weight_tier_mode, 'auto7d_reset')
  assert.equal(nVm.auto_weight_tier, 5)
  assert.equal(nCodex.weight_tier_mode, 'auto7d_reset')
  assert.equal(nCodex.auto_weight_tier, 7)
})
