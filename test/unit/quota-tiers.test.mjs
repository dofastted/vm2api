import { after, before, test } from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { openTestDatabase } from '../lib/pg-test-db.mjs'
import {
  DEFAULT_TIER_POLICIES,
  accountTierKey,
  mergeTierMaps,
  normalizeTiers,
  resolveTierKey,
  resolveTierPolicy,
  syncTierConcurrencyIfInherited,
} from '../../src/lib/pool/quota-tiers.mjs'
import { AccountQuota } from '../../src/lib/pool/account-quota.mjs'
import { buildRouting } from '../../src/lib/admin/panel-api.mjs'
import { createRoutingRuntime } from '../../src/lib/admin/routing-runtime.mjs'
import { resolveSlotTier } from '../../src/lib/pool/slot-model-gate.mjs'
import { listVms } from '../../src/lib/vm/vm-registry.mjs'

let pg = null
const tmpDirs = []
const quotas = []

before(async () => {
  pg = await openTestDatabase({ prefix: 'quota_tiers', global: true })
})

after(async () => {
  for (const q of quotas) {
    await q.close().catch(() => {})
  }
  for (const dir of tmpDirs) {
    fs.rmSync(dir, { recursive: true, force: true })
  }
  await pg?.close()
})

function tmpDir() {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-tiers-'))
  tmpDirs.push(dir)
  return dir
}

function makeQuota(opts) {
  const q = new AccountQuota(opts)
  quotas.push(q)
  return q
}

test('normalizeTiers fills product defaults', () => {
  const tiers = normalizeTiers()
  assert.deepEqual(tiers.default, DEFAULT_TIER_POLICIES.default)
  assert.deepEqual(tiers.pro, DEFAULT_TIER_POLICIES.pro)
  assert.deepEqual(tiers.max, DEFAULT_TIER_POLICIES.max)
})

test('normalizeTiers reads limit_5h and aliases old safety_ratio', () => {
  const fromNew = normalizeTiers({
    pro: { max_concurrency: 3, limit_5h: 0.7, limit_7d: 0.6 },
  })
  assert.equal(fromNew.pro.limit_5h, 0.7)
  assert.equal(fromNew.pro.safety_ratio, 0.7)
  assert.equal(fromNew.pro.limit_7d, 0.6)
  assert.equal(fromNew.pro.weekly_safety_ratio, 0.6)

  const fromOld = normalizeTiers({
    pro: { max_concurrency: 3, safety_ratio: 0.7, weekly_safety_ratio: 0.6, warn_ratio: 0.55 },
  })
  assert.equal(fromOld.pro.limit_5h, 0.7)
  assert.equal(fromOld.pro.limit_7d, 0.6)
  const legacy = normalizeTiers({ pro: { max_sessions: 3, session_idle_min: 9 } })
  assert.equal(Object.hasOwn(legacy.pro, 'max_sessions'), false)
  assert.equal(Object.hasOwn(legacy.pro, 'session_idle_min'), false)
})

test('resolveTierKey maps unknown to default', () => {
  assert.equal(resolveTierKey('pro'), 'pro')
  assert.equal(resolveTierKey('MAX'), 'max')
  assert.equal(resolveTierKey('unknown'), 'default')
  assert.equal(accountTierKey({ unified: { account_tier: 'pro' } }), 'pro')
})

test('mergeTierMaps only overlays provided keys', () => {
  const merged = mergeTierMaps(
    { pro: { max_concurrency: 2, safety_ratio: 0.85 } },
    { pro: { weekly_safety_ratio: 0.6 }, max: { max_concurrency: 8 } },
  )
  assert.equal(merged.pro.max_concurrency, 2)
  assert.equal(merged.pro.weekly_safety_ratio, 0.6)
  assert.equal(merged.max.max_concurrency, 8)
})

test('buildRouting returns tiers so the panel can re-render a save', async () => {
  const data = (
    await buildRouting({
      routingConfig: { sticky: {}, quota: {}, concurrency: {} },
    })
  ).data
  assert.ok(data.tiers.pro)
  assert.equal(data.tiers.pro.max_concurrency, 2)
  assert.equal(data.tiers.pro.limit_5h, 0.85)
  assert.equal(data.tiers.pro.limit_7d, 0.8)
  assert.equal(data.tiers.pro.weekly_safety_ratio, 0.8)
  assert.equal(data.tiers.max.max_concurrency, 4)
})

test('buildRouting returns normalized vm defaults', async () => {
  const data = (
    await buildRouting({
      routingConfig: { sticky: {}, quota: {}, concurrency: {} },
    })
  ).data
  assert.equal(data.vm.default_runtime, 'docker')
  assert.equal(data.vm.memory, '512m')
  assert.equal(data.vm.vcpus, 2)
  assert.equal(data.vm.disk_gb, 1)
  assert.equal(data.vm.allow_tcg, false)
})

test('buildRouting defaults a missing thinking display to summarized', async () => {
  const data = (
    await buildRouting({
      routingConfig: { sticky: {}, quota: {}, concurrency: {} },
    })
  ).data
  assert.equal(data.compatibility.thinking_display, 'summarized')
  const pinned = (
    await buildRouting({
      routingConfig: { compatibility: { thinking_display: 'passthrough' } },
    })
  ).data
  assert.equal(pinned.compatibility.thinking_display, 'passthrough')
})

test('buildRouting exposes effective Codex routing to the panel', async () => {
  const data = (
    await buildRouting({
      routingConfig: { codex: { clients: { official_codex: 'allow' } } },
    })
  ).data
  assert.equal(data.codex.clients.official_codex, 'allow')
  assert.equal(data.codex.clients.openai_compatible, 'allow')
  assert.equal(data.codex.protocols['openai.responses'].enabled, true)
})

test('buildRouting exposes normalized batch_group config to the panel', async () => {
  const defaults = (
    await buildRouting({
      routingConfig: {},
    })
  ).data
  assert.deepEqual(defaults.batch_group, {
    enabled: false,
    enabled_for_all: false,
    keys: [],
    min: 1,
    max: 0,
    per_member_concurrency: 3,
    idle_ttl_s: 900,
    observe: false,
  })
  const configured = (
    await buildRouting({
      routingConfig: { batch_group: { enabled: true, enabled_for_all: true, min: 3, max: 8 } },
    })
  ).data
  assert.equal(configured.batch_group.enabled, true)
  assert.equal(configured.batch_group.enabled_for_all, true)
  assert.equal(configured.batch_group.min, 3)
  assert.equal(configured.batch_group.max, 8)
})

test('canAccept uses per-tier 5h and weekly lines', () => {
  const q = makeQuota({
    dataDir: tmpDir(),
    config: {
      quota: { block_on_5h: true, block_on_7d: true, gate_overshoot: 0 },
      tiers: {
        default: { max_concurrency: 2, safety_ratio: 0.85, weekly_safety_ratio: 0.8, warn_ratio: 0.75 },
        pro: { max_concurrency: 2, safety_ratio: 0.85, weekly_safety_ratio: 0.8, warn_ratio: 0.75 },
        max: { max_concurrency: 4, safety_ratio: 0.95, weekly_safety_ratio: 0.95, warn_ratio: 0.85 },
      },
    },
  })
  q.ensure({ account_id: 'pro-1' })
  q.setAccountTier('pro-1', 'pro')
  q.ingestHeaders('pro-1', { 'anthropic-ratelimit-unified-5h-utilization': '0.86' })
  assert.equal(q.canAccept('pro-1').reason, 'quota_5h_safety')

  q.ensure({ account_id: 'max-1' })
  q.setAccountTier('max-1', 'max')
  q.ingestHeaders('max-1', {
    'anthropic-ratelimit-unified-5h-utilization': '0.86',
    'anthropic-ratelimit-unified-7d-utilization': '0.90',
  })
  assert.equal(q.canAccept('max-1').ok, true, 'Max 5h/7d stay under 95%')

  q.ingestHeaders('max-1', { 'anthropic-ratelimit-unified-7d-utilization': '0.96' })
  assert.equal(q.canAccept('max-1').reason, 'quota_7d_safety')
})

test('reloadConfig picks up saved weekly line without process restart shape', () => {
  const q = makeQuota({ dataDir: tmpDir(), config: {} })
  q.ensure({ account_id: 'p' })
  q.setAccountTier('p', 'pro')
  // Pro default 7d line 0.80 + default 0.05 overshoot.
  q.ingestHeaders('p', { 'anthropic-ratelimit-unified-7d-utilization': '0.86' })
  assert.equal(q.canAccept('p').reason, 'quota_7d_safety')
  q.reloadConfig({
    quota: { block_on_5h: true, block_on_7d: true },
    tiers: { pro: { max_concurrency: 2, safety_ratio: 0.85, weekly_safety_ratio: 0.9, warn_ratio: 0.75 } },
  })
  assert.equal(q.canAccept('p').ok, true)
})

test('applyTierConcurrency writes only the matching tier', () => {
  const q = makeQuota({
    dataDir: tmpDir(),
    config: { concurrency: { default_max_per_account: 20 } },
    accounts: [
      { account_id: 'a-pro', vm_id: 'vm-1', max_concurrency: 20 },
      { account_id: 'a-max', vm_id: 'vm-2', max_concurrency: 20 },
    ],
  })
  q.setAccountTier('a-pro', 'pro')
  q.setAccountTier('a-max', 'max')
  q.applyTierConcurrency({
    default: { max_concurrency: 2 },
    pro: { max_concurrency: 2 },
    max: { max_concurrency: 4 },
  })
  assert.equal(q.repo.get('a-pro').max_concurrency, 2)
  assert.equal(q.repo.get('a-max').max_concurrency, 4)
})

test('applyTierRpm writes only the matching tier and skips override', () => {
  const q = makeQuota({
    dataDir: tmpDir(),
    config: {},
    accounts: [
      { account_id: 'r-pro', vm_id: 'vm-1', max_rpm: 0 },
      { account_id: 'r-max', vm_id: 'vm-2', max_rpm: 0 },
      { account_id: 'r-pin', vm_id: 'vm-3', max_rpm: 99 },
    ],
  })
  q.setAccountTier('r-pro', 'pro')
  q.setAccountTier('r-max', 'max')
  q.setMaxRpm('r-pin', 99, { override: true })
  q.applyTierRpm({
    default: { max_rpm: 10 },
    pro: { max_rpm: 15 },
    max: { max_rpm: 30 },
  })
  assert.equal(q.repo.get('r-pro').max_rpm, 15)
  assert.equal(q.repo.get('r-max').max_rpm, 30)
  assert.equal(q.repo.get('r-pin').max_rpm, 99)
})

test('resolveTierPolicy reads live config', () => {
  const p = resolveTierPolicy(
    {
      tiers: { max: { max_concurrency: 8, safety_ratio: 0.9, weekly_safety_ratio: 0.7, warn_ratio: 0.6 } },
    },
    'max',
  )
  assert.equal(p.max_concurrency, 8)
  assert.equal(p.limit_7d, 0.7)
  assert.equal(p.weekly_safety_ratio, 0.7)
})

test('saving Pro 5h=80% lands on policyFor limit_5h', () => {
  const q = makeQuota({
    dataDir: tmpDir(),
    config: {
      quota: { block_on_5h: true, block_on_7d: true, gate_overshoot: 0 },
      tiers: normalizeTiers({
        pro: { limit_5h: 0.8, limit_7d: 0.8, max_concurrency: 2 },
      }),
    },
  })
  q.ensure({ account_id: 'pro-80' })
  q.setAccountTier('pro-80', 'pro')
  assert.equal(q.policyFor(q.repo.get('pro-80')).limit_5h, 0.8)
  q.ingestHeaders('pro-80', { 'anthropic-ratelimit-unified-5h-utilization': '0.81' })
  assert.equal(q.canAccept('pro-80').reason, 'quota_5h_safety')
})

test('Pro 95% runs one call at a time from 90% and blocks at line + overshoot', () => {
  const q = makeQuota({
    dataDir: tmpDir(),
    config: {
      quota: { block_on_5h: true, block_on_7d: true },
      tiers: normalizeTiers({
        pro: { limit_5h: 0.95, limit_7d: 0.95, max_concurrency: 4 },
      }),
    },
  })
  q.ensure({ account_id: 'pro-95' })
  q.setAccountTier('pro-95', 'pro')
  q.ingestHeaders('pro-95', {
    'anthropic-ratelimit-unified-5h-utilization': '0.9',
    'anthropic-ratelimit-unified-5h-status': 'allowed',
  })
  assert.equal(q.canAccept('pro-95').ok, true)
  q.inflight.set('pro-95', 1)
  assert.equal(q.canAccept('pro-95').reason, 'quota_band_inflight')
  q.inflight.set('pro-95', 0)
  q.ingestHeaders('pro-95', {
    'anthropic-ratelimit-unified-5h-utilization': '0.96',
    'anthropic-ratelimit-unified-5h-status': 'allowed',
  })
  assert.equal(q.canAccept('pro-95').ok, true, 'past the line but inside the 5% overshoot')
  q.ingestHeaders('pro-95', {
    'anthropic-ratelimit-unified-5h-utilization': '1',
    'anthropic-ratelimit-unified-5h-status': 'allowed',
  })
  assert.equal(q.canAccept('pro-95').reason, 'quota_5h_safety')
})

test('reloadConfig applies conc and rpm without rewriting account rows', () => {
  const q = makeQuota({
    dataDir: tmpDir(),
    config: {
      quota: { block_on_5h: true, block_on_7d: true },
      tiers: { default: { max_concurrency: 2, max_rpm: 0 } },
    },
  })
  q.ensure({ account_id: 'live' })
  const acc = q.repo.get('live')
  assert.equal(q.limitFor(acc), 2)
  assert.equal(q.rpmLimitFor(acc), 0)
  q.reloadConfig({
    quota: { block_on_5h: true, block_on_7d: true },
    tiers: { default: { max_concurrency: 8, max_rpm: 12 } },
  })
  assert.equal(q.limitFor(q.repo.get('live')), 8)
  assert.equal(q.rpmLimitFor(q.repo.get('live')), 12)
})

test('manual conc and rpm pins ignore live tier', () => {
  const q = makeQuota({ dataDir: tmpDir(), config: {} })
  q.ensure({ account_id: 'pin' })
  q.setMaxConcurrency('pin', 1, { override: true })
  q.setMaxRpm('pin', 2, { override: true })
  q.reloadConfig({
    quota: { block_on_5h: true, block_on_7d: true },
    tiers: { default: { max_concurrency: 8, max_rpm: 60 } },
  })
  assert.equal(q.limitFor(q.repo.get('pin')), 1)
  assert.equal(q.rpmLimitFor(q.repo.get('pin')), 2)
})

test('syncTierConcurrencyIfInherited syncs both inherited concurrency and RPM while respecting individual pins (#2801)', () => {
  const concCalls = []
  const rpmCalls = []
  const routingConfig = {
    tiers: {
      pro: { max_concurrency: 2, max_rpm: 15 },
      max: { max_concurrency: 10, max_rpm: 60 },
    },
  }

  const changedBoth = syncTierConcurrencyIfInherited({
    vm: { id: 'vm-max', policy: { maxConcurrency: 2, concurrencyOverride: false, maxRpm: 15, rpmOverride: false } },
    vmId: 'vm-max',
    tier: 'max',
    routingConfig,
    applyVmConcurrency: (id, v, opts) => concCalls.push([id, v, opts]),
    applyVmRpm: (id, v, opts) => rpmCalls.push([id, v, opts]),
  })
  assert.equal(changedBoth, true)
  assert.deepEqual(concCalls, [['vm-max', 10, { override: false }]])
  assert.deepEqual(rpmCalls, [['vm-max', 60, { override: false }]])

  // When concurrency is pinned by hand (`concurrencyOverride: true`) and RPM is inherited, only RPM updates.
  concCalls.length = 0
  rpmCalls.length = 0
  const changedRpmOnly = syncTierConcurrencyIfInherited({
    vm: { id: 'vm-pin-conc', policy: { maxConcurrency: 4, concurrencyOverride: true, maxRpm: 15, rpmOverride: false } },
    vmId: 'vm-pin-conc',
    tier: 'max',
    routingConfig,
    applyVmConcurrency: (id, v, opts) => concCalls.push([id, v, opts]),
    applyVmRpm: (id, v, opts) => rpmCalls.push([id, v, opts]),
  })
  assert.equal(changedRpmOnly, true)
  assert.deepEqual(concCalls, [])
  assert.deepEqual(rpmCalls, [['vm-pin-conc', 60, { override: false }]])

  // When RPM is pinned by hand (`rpmOverride: true`) and concurrency is inherited, only concurrency updates.
  concCalls.length = 0
  rpmCalls.length = 0
  const changedConcOnly = syncTierConcurrencyIfInherited({
    vm: { id: 'vm-pin-rpm', policy: { maxConcurrency: 2, concurrencyOverride: false, maxRpm: 7, rpmOverride: true } },
    vmId: 'vm-pin-rpm',
    tier: 'max',
    routingConfig,
    applyVmConcurrency: (id, v, opts) => concCalls.push([id, v, opts]),
    applyVmRpm: (id, v, opts) => rpmCalls.push([id, v, opts]),
  })
  assert.equal(changedConcOnly, true)
  assert.deepEqual(concCalls, [['vm-pin-rpm', 10, { override: false }]])
  assert.deepEqual(rpmCalls, [])

  // Already matching values produce zero writes.
  concCalls.length = 0
  rpmCalls.length = 0
  const unchanged = syncTierConcurrencyIfInherited({
    vm: { id: 'vm-match', policy: { maxConcurrency: 10, concurrencyOverride: false, maxRpm: 60, rpmOverride: false } },
    vmId: 'vm-match',
    tier: 'max',
    routingConfig,
    applyVmConcurrency: (id, v, opts) => concCalls.push([id, v, opts]),
    applyVmRpm: (id, v, opts) => rpmCalls.push([id, v, opts]),
  })
  assert.equal(unchanged, false)
  assert.deepEqual(concCalls, [])
  assert.deepEqual(rpmCalls, [])
})

test('routing tier concurrency/RPM push and inheritVmScheduling follow the scheduler tier: unconfirmed pro/default stays Pro until a probe confirms Max (#2801)', (t) => {
  const root = tmpDir()
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const routingFile = path.join(root, 'routing.json')
  const routingConfig = {
    tiers: normalizeTiers({
      pro: { max_concurrency: 2, max_rpm: 12 },
      max: { max_concurrency: 10, max_rpm: 60 },
    }),
  }
  fs.writeFileSync(routingFile, JSON.stringify(routingConfig))

  const writeSlot = (
    id,
    claude,
    policy = { maxConcurrency: 5, concurrencyOverride: false, maxRpm: 0, rpmOverride: false },
  ) => {
    const dir = path.join(root, 'vms')
    fs.mkdirSync(dir, { recursive: true })
    fs.writeFileSync(
      path.join(dir, `${id}.json`),
      JSON.stringify({
        id,
        name: id,
        status: 'running',
        claude: { has_access: true, has_refresh: true, ...claude },
        policy,
      }),
    )
  }

  // Slot A: unconfirmed `pro / default` in vm.json; passive Fable 7d_oi headers look like Max, but the scheduler
  // (`resolveSlotTier`) vetoes that with the explicit Pro classification, so limits must stay Pro.
  writeSlot('vm-a', {
    account_uuid: 'acc-a',
    account_tier: 'pro',
    account_tier_source: 'default',
    rate_limit_tier: 'default_claude_max_5x',
  })
  // Slot B: unconfirmed `pro / default` in vm.json with `usage_has_fable: true` in accountQuota: same veto.
  writeSlot('vm-b', {
    account_uuid: 'acc-b',
    account_tier: 'pro',
    account_tier_source: 'default',
  })
  // Slot D: stale Max evidence on the account row (`max / usage`, e.g. left over from an earlier credential) while
  // vm.json explicitly says `pro / default`. This is exactly what the scheduler's Pro veto exists for.
  writeSlot('vm-d', {
    account_uuid: 'acc-d',
    account_tier: 'pro',
    account_tier_source: 'default',
  })
  // Slot N: no credential and no stored tier. It keeps the account-derived `default` tier policy (RPM 0), not Pro.
  writeSlot('vm-n', { account_uuid: 'acc-n', has_access: false, has_refresh: false })
  // Slot F: vm.json still says `pro / default`, but the account row already carries a verified `max / profile`
  // (the probe updated the account before vm.json was rewritten): the scheduler already treats it as Max.
  writeSlot('vm-f', {
    account_uuid: 'acc-f',
    account_tier: 'pro',
    account_tier_source: 'default',
  })
  // Slot E: no stored tier at all. The scheduler is fed `listVms` summaries, and `summarizeVm` fills in
  // `account_tier: 'pro'` for a slot with a token, which `resolveSlotTier` treats as an explicit Pro: Fable
  // usage evidence alone does not lift it, so inherited limits stay Pro there as well.
  writeSlot('vm-e', { account_uuid: 'acc-e' })
  // Slot M: confirmed Max (`max / profile`).
  writeSlot('vm-m', {
    account_uuid: 'acc-m',
    account_tier: 'max',
    account_tier_source: 'profile',
    rate_limit_tier: 'default_claude_max_5x',
  })
  // Slot P: verified Pro (`default_claude_ai` rate metadata vetoes unverified Fable headers).
  writeSlot('vm-p', {
    account_uuid: 'acc-p',
    account_tier: 'pro',
    account_tier_source: 'default',
    rate_limit_tier: 'default_claude_ai',
  })

  const accounts = new Map([
    [
      'acc-a',
      {
        account_id: 'acc-a',
        unified: {
          headers: {
            '7d_oi': { utilization: 0.15, status: 'allowed', reset: '2026-12-14T00:00:00.000Z' },
          },
        },
      },
    ],
    [
      'acc-b',
      {
        account_id: 'acc-b',
        unified: { usage_has_fable: true },
      },
    ],
    ['acc-m', { account_id: 'acc-m', unified: {} }],
    ['acc-n', { account_id: 'acc-n', unified: {} }],
    [
      'acc-d',
      { account_id: 'acc-d', unified: { account_tier: 'max', account_tier_source: 'usage', usage_has_fable: true } },
    ],
    [
      'acc-f',
      { account_id: 'acc-f', unified: { account_tier: 'max', account_tier_source: 'profile', usage_has_fable: true } },
    ],
    [
      'acc-e',
      {
        account_id: 'acc-e',
        unified: {
          usage_has_fable: true,
          headers: { '7d_oi': { utilization: 0.1, status: 'allowed', reset: '2026-12-14T00:00:00.000Z' } },
        },
      },
    ],
    [
      'acc-p',
      {
        account_id: 'acc-p',
        unified: {
          headers: {
            '7d_oi': { utilization: 0.15, status: 'allowed', reset: '2026-12-14T00:00:00.000Z' },
          },
        },
      },
    ],
  ])

  const runtime = createRoutingRuntime({
    cfg: { paths: { project: root } },
    routingConfigPath: routingFile,
    routingConfig,
    accountQuota: {
      repo: { get: (id) => accounts.get(id) || null },
      setMaxConcurrency() {},
      setMaxConcurrencyForVm() {},
      setMaxRpm() {},
      setMaxRpmForVm() {},
      applyTierConcurrency() {},
      applyTierRpm() {},
    },
  })

  const concApplied = runtime.applyRoutingTierConcurrency(routingConfig.tiers)
  // vm-n starts at concurrency 5 and the default tier says 2, so it is rewritten.
  assert.deepEqual(concApplied, { default: 1, pro: 5, max: 2, skipped: 0 })
  const rpmApplied = runtime.applyRoutingTierRpm(routingConfig.tiers)
  // vm-n is `default` tier whose RPM policy is 0, the same as its starting value, so it is not rewritten.
  assert.deepEqual(rpmApplied, { default: 0, pro: 5, max: 2, skipped: 0 })

  const readPolicy = (id) => JSON.parse(fs.readFileSync(path.join(root, 'vms', `${id}.json`), 'utf8')).policy
  for (const id of ['vm-a', 'vm-b', 'vm-p', 'vm-e', 'vm-d']) {
    assert.equal(readPolicy(id).maxConcurrency, 2, `${id} unconfirmed/Pro keeps Pro concurrency`)
    assert.equal(readPolicy(id).maxRpm, 12, `${id} unconfirmed/Pro keeps Pro RPM`)
  }
  assert.equal(readPolicy('vm-n').maxConcurrency, 2, 'no credential: default tier concurrency, not Pro and not Max')
  assert.equal(readPolicy('vm-n').maxRpm, 0, 'no credential: default tier RPM')
  for (const id of ['vm-m', 'vm-f']) {
    assert.equal(readPolicy(id).maxConcurrency, 10, `${id} is Max for the scheduler, so Max concurrency`)
    assert.equal(readPolicy(id).maxRpm, 60, `${id} is Max for the scheduler, so Max RPM`)
  }

  // Same tier as the scheduler computes from the same `listVms` summaries it is fed (server.mjs getVms).
  const tiers = {}
  for (const vm of listVms(root)) {
    if (vm.id === 'vm-n') continue
    const acc = accounts.get(vm.claude?.account_uuid || vm.account_uuid)
    tiers[vm.id] = resolveSlotTier(vm, acc)
    assert.equal(runtime.vmTierKey(vm), tiers[vm.id], vm.id)
  }
  // The one deliberate difference: a slot with no credential and no tier is not a schedulable Claude node, so it
  // keeps dev's account-derived `default` tier policy here instead of the scheduler's blanket `pro`.
  const vmN = listVms(root).find((vm) => vm.id === 'vm-n')
  assert.equal(resolveSlotTier(vmN, accounts.get('acc-n')), 'pro')
  assert.equal(runtime.vmTierKey(vmN), 'default')
  assert.deepEqual(tiers, {
    'vm-a': 'pro',
    'vm-b': 'pro',
    'vm-p': 'pro',
    'vm-e': 'pro',
    'vm-d': 'pro',
    'vm-m': 'max',
    'vm-f': 'max',
  })

  // Once a probe confirms Max (`max / usage` persisted), the next push moves vm-a to Max.
  const vmAFile = path.join(root, 'vms', 'vm-a.json')
  const vmA = JSON.parse(fs.readFileSync(vmAFile, 'utf8'))
  vmA.claude.account_tier = 'max'
  vmA.claude.account_tier_source = 'usage'
  fs.writeFileSync(vmAFile, JSON.stringify(vmA))
  runtime.applyRoutingTierConcurrency(routingConfig.tiers)
  runtime.applyRoutingTierRpm(routingConfig.tiers)
  assert.equal(readPolicy('vm-a').maxConcurrency, 10)
  assert.equal(readPolicy('vm-a').maxRpm, 60)

  // Pin vm-a manually to 3 concurrency / 7 rpm, then drop pin via inheritVmScheduling -> back to Max (10 / 60).
  runtime.applyVmConcurrency('vm-a', 3, { override: true })
  runtime.applyVmRpm('vm-a', 7, { override: true })
  assert.equal(readPolicy('vm-a').maxConcurrency, 3)
  assert.equal(readPolicy('vm-a').maxRpm, 7)
  runtime.inheritVmScheduling('vm-a', { concurrency: true, rpm: true })
  assert.equal(readPolicy('vm-a').maxConcurrency, 10)
  assert.equal(readPolicy('vm-a').maxRpm, 60)
})
