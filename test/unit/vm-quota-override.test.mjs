import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { AccountQuota } from '../../src/lib/pool/account-quota.mjs'
import { openCaseDatabase, openTestDatabase } from '../lib/pg-test-db.mjs'
import { DailySessionGateRepo } from '../../src/lib/db/repos/daily-session-gate-repo.mjs'
import {
  DAILY_SESSION_LIMIT_MAX,
  DAILY_SESSION_PLATFORM_ANTHROPIC,
  DAILY_SESSION_TIERS,
  DailySessionGate,
  createDailySessionGate,
  isAnthropicSessionVm,
  mergeDailySessionGate,
  normalizeDailySessionGate,
  resolveAccountSessionKey,
  resolveAnthropicSessionTier,
  resolveDayWindow,
  resolveEffectiveDailySessionPolicy,
  resolveInheritedDailySessionLimit,
  shouldGateSchedulerLease,
  validateDailySessionGatePatch,
} from '../../src/lib/pool/daily-session-gate.mjs'
import {
  applyVmQuotaConfig,
  applyVmQuotaPolicy,
  parseVmQuotaOverride,
  vmQuotaOverrideOf,
  vmQuotaView,
} from '../../src/lib/pool/vm-quota-override.mjs'

async function quota(t) {
  return new AccountQuota({
    db: await openCaseDatabase(t),
    config: {
      quota: { block_on_5h: true, block_on_7d: true },
      tiers: { default: { limit_5h: 0.85, limit_7d: 0.8, max_concurrency: 4 } },
    },
    accounts: [
      { account_id: 'acc-a', vm_id: 'vm-a' },
      { account_id: 'acc-b', vm_id: 'vm-b' },
    ],
  })
}

function setUtil(q, accountId, u5, u7 = 0.1) {
  q.ingestHeaders(
    accountId,
    {
      'anthropic-ratelimit-unified-5h-utilization': String(u5),
      'anthropic-ratelimit-unified-7d-utilization': String(u7),
      'anthropic-ratelimit-unified-5h-reset': new Date(Date.now() + 3600_000).toISOString(),
    },
    {},
  )
}

test('VM 5h threshold override only moves that VM gate', async (t) => {
  const q = await quota(t)
  q.setVmQuotaOverride('vm-a', { limit_5h: 0.95 })
  setUtil(q, 'acc-a', 0.9)
  setUtil(q, 'acc-b', 0.9)
  assert.equal(q.canAccept('acc-a').ok, true)
  assert.equal(q.canAccept('acc-b').reason, 'quota_5h_safety')
})

test('VM block switch off lets the slot run past its threshold; clearing restores global', async (t) => {
  const q = await quota(t)
  setUtil(q, 'acc-a', 0.9)
  q.setVmQuotaOverride('vm-a', { block_on_5h: false })
  assert.equal(q.canAccept('acc-a').ok, true)
  q.setVmQuotaOverride('vm-a', null)
  assert.equal(q.canAccept('acc-a').reason, 'quota_5h_safety')
})

test('parseVmQuotaOverride rejects out-of-range and unknown fields, null field follows global', () => {
  assert.deepEqual(parseVmQuotaOverride({ limit_5h: 0.9, limit_7d: null }), {
    ok: true,
    value: { limit_5h: 0.9 },
  })
  assert.deepEqual(parseVmQuotaOverride({ limit_5h: null }), { ok: true, value: null })
  assert.equal(parseVmQuotaOverride({ limit_5h: 0.2 }).ok, false)
  assert.equal(parseVmQuotaOverride({ limit_7d: 1.5 }).ok, false)
  assert.equal(parseVmQuotaOverride({ block_on_5h: 'yes' }).ok, false)
  assert.equal(parseVmQuotaOverride({ max_concurrency: 4 }).ok, false)
})

test('stored session window fields are ignored on read', () => {
  assert.deepEqual(vmQuotaOverrideOf({ policy: { quota: { limit_5h: 0.9, max_sessions: 2, session_idle_min: 5 } } }), {
    limit_5h: 0.9,
  })
  assert.equal(parseVmQuotaOverride({ max_sessions: 1 }).ok, false)
})

test('per-VM daily_session_limit override parses, applies, and renders vmQuotaView cleanly', () => {
  assert.deepEqual(parseVmQuotaOverride({ daily_session_limit: null }), { ok: true, value: null })
  assert.deepEqual(parseVmQuotaOverride({ daily_session_limit: 0 }), { ok: true, value: { daily_session_limit: 0 } })
  assert.deepEqual(parseVmQuotaOverride({ daily_session_limit: 1 }), { ok: true, value: { daily_session_limit: 1 } })
  assert.deepEqual(parseVmQuotaOverride({ daily_session_limit: DAILY_SESSION_LIMIT_MAX }), {
    ok: true,
    value: { daily_session_limit: DAILY_SESSION_LIMIT_MAX },
  })
  for (const bad of [-1, DAILY_SESSION_LIMIT_MAX + 1, 1.5, '10', true, Number.NaN, Number.POSITIVE_INFINITY]) {
    assert.equal(parseVmQuotaOverride({ daily_session_limit: bad }).ok, false, `should reject ${String(bad)}`)
  }

  assert.deepEqual(vmQuotaOverrideOf({ policy: { quota: { daily_session_limit: 0 } } }), { daily_session_limit: 0 })
  assert.deepEqual(vmQuotaOverrideOf({ policy: { quota: { daily_session_limit: -5, limit_5h: 0.9 } } }), {
    limit_5h: 0.9,
  })

  const basePolicy = { limit_5h: 0.85, limit_7d: 0.8 }
  const baseQuota = { block_on_5h: true, block_on_7d: true }

  // Inherited view uses extra inherited limit; override 0 explicitly beats inherited 20
  assert.equal(vmQuotaView(basePolicy, baseQuota, { daily_session_limit: 20 }).daily_session_limit, 20)
  const zeroOverride = { daily_session_limit: 0 }
  assert.equal(
    vmQuotaView(applyVmQuotaPolicy(basePolicy, zeroOverride), applyVmQuotaConfig(baseQuota, zeroOverride), {
      daily_session_limit: 20,
    }).daily_session_limit,
    0,
  )
  const capOverride = { daily_session_limit: 35 }
  assert.equal(
    vmQuotaView(applyVmQuotaPolicy(basePolicy, capOverride), applyVmQuotaConfig(baseQuota, capOverride), {
      daily_session_limit: 0,
    }).daily_session_limit,
    35,
  )
  // Legacy 2-arg call remains backward-compatible
  assert.equal(vmQuotaView(basePolicy, baseQuota).daily_session_limit, 0)
})

test('resolveAnthropicSessionTier covers all 6 tiers, default_claude_ai veto, free/unknown, and Codex bypass', () => {
  assert.deepEqual(DAILY_SESSION_TIERS, ['default', 'pro', 'max_5x', 'max_20x', 'team', 'enterprise'])

  // rate_limit_tier precedence
  assert.equal(
    resolveAnthropicSessionTier({ claude: { rate_limit_tier: 'default_claude_max_20x', subscription_type: 'max' } }),
    'max_20x',
  )
  assert.equal(resolveAnthropicSessionTier({ rate_limit_tier: 'max_20x' }), 'max_20x')
  assert.equal(resolveAnthropicSessionTier({ rate_limit_tier: '20x' }), 'max_20x')
  assert.equal(
    resolveAnthropicSessionTier({ claude: { rate_limit_tier: 'default_claude_max_5x', subscription_type: 'max' } }),
    'max_5x',
  )
  assert.equal(resolveAnthropicSessionTier({ rate_limit_tier: '5x' }), 'max_5x')
  assert.equal(resolveAnthropicSessionTier({ rate_limit_tier: 'default_claude_enterprise' }), 'enterprise')
  assert.equal(resolveAnthropicSessionTier({ rate_limit_tier: 'default_claude_team' }), 'team')

  // subscription_type precedence
  assert.equal(resolveAnthropicSessionTier({ claude: { subscription_type: 'Enterprise' } }), 'enterprise')
  assert.equal(resolveAnthropicSessionTier({ subscription_type: 'team' }), 'team')
  assert.equal(resolveAnthropicSessionTier({ subscription_type: 'pro' }), 'pro')
  assert.equal(resolveAnthropicSessionTier({ subscription_type: 'max' }), 'max_5x')
  assert.equal(
    resolveAnthropicSessionTier({ subscription_type: 'free', rate_limit_tier: 'default_claude_ai' }),
    'default',
  )

  // default_claude_ai vetoes usage-derived account_tier=max
  assert.equal(
    resolveAnthropicSessionTier({ claude: { rate_limit_tier: 'default_claude_ai', account_tier: 'max' } }),
    'pro',
  )
  assert.equal(resolveAnthropicSessionTier({ claude: { account_tier: 'max' } }), 'max_5x')
  assert.equal(resolveAnthropicSessionTier({ claude: { account_tier: 'pro' } }), 'pro')
  assert.equal(resolveAnthropicSessionTier({ id: 'vm-unknown' }), 'default')

  // Account key SSOT
  assert.equal(resolveAccountSessionKey({ id: 'vm-1', claude: { account_uuid: 'acc-uuid-1' } }), 'acc-uuid-1')
  assert.equal(resolveAccountSessionKey({ id: 'vm-1', account_uuid: 'acc-uuid-2' }), 'acc-uuid-2')
  assert.equal(resolveAccountSessionKey({ id: 'vm-fallback' }), 'vm-fallback')

  // Anthropic-only check
  assert.equal(isAnthropicSessionVm({ id: 'vm-claude' }), true)
  assert.equal(isAnthropicSessionVm({ id: 'vm-codex', kind: 'codex' }), false)
  assert.equal(isAnthropicSessionVm({ id: 'vm-openai', provider: 'openai' }), false)
  assert.equal(isAnthropicSessionVm({ id: 'vm-gemini', platform: 'gemini' }), false)
})

test('resolveEffectiveDailySessionPolicy enforces override precedence and never falls back to default when tier=0', () => {
  const gateOn = {
    enabled: true,
    reset_timezone: 'UTC',
    tier_limits: { default: 10, pro: 0, max_5x: 50, max_20x: 100, team: 80, enterprise: 200 },
  }
  const gateOff = { ...gateOn, enabled: false }

  const proVm = { id: 'vm-pro', claude: { subscription_type: 'pro' } }
  const max5Vm = { id: 'vm-m5', claude: { rate_limit_tier: 'default_claude_max_5x' } }
  const codexVm = { id: 'vm-codex', kind: 'codex' }

  // Tier=0 means unlimited, never silently falls back to default=10
  assert.deepEqual(resolveEffectiveDailySessionPolicy(proVm, gateOn), {
    enabled: true,
    active: false,
    limit: 0,
    tier_key: 'pro',
    source: 'tier',
  })
  assert.equal(resolveInheritedDailySessionLimit(proVm, gateOn), 0)
  assert.equal(resolveInheritedDailySessionLimit(max5Vm, gateOn), 50)

  // Global disabled -> master off (zero behavior change; per-VM positive overrides stay dormant)
  assert.deepEqual(resolveEffectiveDailySessionPolicy(max5Vm, gateOff), {
    enabled: false,
    active: false,
    limit: 0,
    tier_key: 'max_5x',
    source: 'disabled',
  })
  const cappedWhileOff = { ...max5Vm, policy: { quota: { daily_session_limit: 12 } } }
  assert.deepEqual(resolveEffectiveDailySessionPolicy(cappedWhileOff, gateOff), {
    enabled: false,
    active: false,
    limit: 0,
    tier_key: 'max_5x',
    source: 'disabled',
  })
  // When global gate is enabled, per-VM positive override activates with source='override'
  assert.deepEqual(resolveEffectiveDailySessionPolicy(cappedWhileOff, gateOn), {
    enabled: true,
    active: true,
    limit: 12,
    tier_key: 'max_5x',
    source: 'override',
  })

  // Per-VM override=0 exempts VM even when global gate enabled
  const exemptedWhileOn = { ...max5Vm, policy: { quota: { daily_session_limit: 0 } } }
  assert.deepEqual(resolveEffectiveDailySessionPolicy(exemptedWhileOn, gateOn), {
    enabled: true,
    active: false,
    limit: 0,
    tier_key: 'max_5x',
    source: 'override',
  })

  // Codex VM is unsupported
  assert.deepEqual(resolveEffectiveDailySessionPolicy(codexVm, gateOn), {
    enabled: true,
    active: false,
    limit: 0,
    tier_key: 'default',
    source: 'unsupported',
  })
})

test('validateDailySessionGatePatch rejects every single invalid rule with code=invalid_quota_config', () => {
  const assertInvalid = (patch, label) => {
    assert.throws(
      () => validateDailySessionGatePatch(patch),
      (err) => err instanceof TypeError && err.code === 'invalid_quota_config',
      `expected invalid_quota_config for ${label}`,
    )
  }

  assertInvalid(null, 'null')
  assertInvalid([], 'array')
  assertInvalid('on', 'string')
  assertInvalid({ extra_key: true }, 'unknown top-level key')
  assertInvalid({ enabled: 'true' }, 'non-boolean enabled')
  assertInvalid({ enabled: 1 }, 'numeric enabled')
  assertInvalid({ reset_timezone: '' }, 'empty timezone')
  assertInvalid({ reset_timezone: 123 }, 'numeric timezone')
  assertInvalid({ reset_timezone: 'Mars/Olympus' }, 'invalid IANA timezone')
  assertInvalid({ reset_timezone: '+08:00' }, 'numeric offset timezone')
  assertInvalid({ tier_limits: null }, 'null tier_limits')
  assertInvalid({ tier_limits: [] }, 'array tier_limits')
  assertInvalid({ tier_limits: { ultra: 10 } }, 'unknown tier key')
  assertInvalid({ tier_limits: { pro: -1 } }, 'negative tier limit')
  assertInvalid({ tier_limits: { pro: 1.5 } }, 'float tier limit')
  assertInvalid({ tier_limits: { pro: '10' } }, 'string tier limit')
  assertInvalid({ tier_limits: { pro: true } }, 'boolean tier limit')
  assertInvalid({ tier_limits: { pro: DAILY_SESSION_LIMIT_MAX + 1 } }, 'over-max tier limit')

  // Valid patches pass
  validateDailySessionGatePatch({})
  validateDailySessionGatePatch({
    enabled: true,
    reset_timezone: 'asia/shanghai',
    tier_limits: { default: 0, pro: 20, max_5x: 50, max_20x: 100, team: 80, enterprise: DAILY_SESSION_LIMIT_MAX },
  })

  const normalized = normalizeDailySessionGate({
    enabled: true,
    reset_timezone: 'asia/shanghai',
    tier_limits: { pro: 25, max_5x: true, team: -3 },
  })
  assert.deepEqual(normalized, {
    enabled: true,
    reset_timezone: 'Asia/Shanghai',
    tier_limits: { default: 0, pro: 25, max_5x: 0, max_20x: 0, team: 0, enterprise: 0 },
  })
  const merged = mergeDailySessionGate(normalized, { tier_limits: { max_5x: 60 } })
  assert.equal(merged.tier_limits.pro, 25)
  assert.equal(merged.tier_limits.max_5x, 60)
  assert.equal(merged.reset_timezone, 'Asia/Shanghai')
})

test('DailySessionGate enforces concurrency reservations, pre-commit release, idempotent commit, shared account_uuid, and SQLite restart hydration', async (t) => {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-dsg-'))
  t.after(() => fs.rmSync(tmpDir, { recursive: true, force: true }))
  const fixture = await openTestDatabase()
  t.after(() => fixture.close())
  const { db, pgPool } = fixture

  const t0 = Date.parse('2026-12-01T10:00:00.000Z')
  const vmA = { id: 'vm-a', claude: { account_uuid: 'acc-shared', subscription_type: 'pro' } }
  const vmB = { id: 'vm-b', claude: { account_uuid: 'acc-shared', subscription_type: 'pro' } }
  const codexVm = { id: 'vm-codex', kind: 'codex' }

  const config = {
    enabled: true,
    reset_timezone: 'UTC',
    tier_limits: { default: 0, pro: 2, max_5x: 0, max_20x: 0, team: 0, enterprise: 0 },
  }
  const gate = createDailySessionGate({ config, db, pgPool })
  await gate.hydrateAsync(t0)

  // Reserve 2 concurrent sessions across two VMs sharing the same account_uuid
  const r1 = await gate.tryReserveNewSessionAsync({ vm: vmA, sessionId: 'sess-1', leaseToken: 'tok-1', now: t0 })
  assert.equal(r1.ok, true)
  assert.equal(r1.reserved, true)
  assert.equal(r1.newlyCapped, false)
  assert.equal(r1.status.pending, 1)
  assert.equal(r1.status.remaining, 1)

  // Duplicate sessionId on another token must not consume a second slot
  const r1Dup = await gate.tryReserveNewSessionAsync({
    vm: vmB,
    sessionId: 'sess-1',
    leaseToken: 'tok-1b',
    now: t0 + 10,
  })
  assert.equal(r1Dup.ok, true)
  assert.equal(r1Dup.duplicate, true)
  assert.equal(r1Dup.status.pending, 1)

  const r2 = await gate.tryReserveNewSessionAsync({ vm: vmB, sessionId: 'sess-2', leaseToken: 'tok-2', now: t0 + 20 })
  assert.equal(r2.ok, true)
  assert.equal(r2.newlyCapped, true)
  assert.equal(r2.status.pending, 2)
  assert.equal(r2.status.remaining, 0)
  assert.equal(r2.status.blocked, true)
  assert.equal(gate.isVmNewSessionsBlocked(vmA, t0 + 25), true)

  // 3rd concurrent new session is rejected while 2 are pending
  const r3Blocked = await gate.tryReserveNewSessionAsync({
    vm: vmA,
    sessionId: 'sess-3',
    leaseToken: 'tok-3',
    now: t0 + 30,
  })
  assert.equal(r3Blocked.ok, false)
  assert.equal(r3Blocked.reason, 'daily_session_limit')

  // Codex VM is never blocked or counted
  assert.equal(
    (await gate.tryReserveNewSessionAsync({ vm: codexVm, sessionId: 'sess-c', leaseToken: 'tok-c', now: t0 + 35 })).ok,
    true,
  )
  assert.equal(gate.statusForVm(codexVm, t0 + 35).source, 'unsupported')

  // Pre-commit failure releases reservation without counting and unblocks
  const rel = await gate.releaseReservationAsync('tok-2', t0 + 40)
  assert.equal(rel.released, true)
  assert.equal(rel.uncapped, true)
  assert.equal(gate.statusForVm(vmA, t0 + 45).pending, 1)
  assert.equal(gate.statusForVm(vmA, t0 + 45).blocked, false)

  // Commit sess-1 (idempotent: second commit is a no-op)
  const c1 = await gate.commitReservationAsync('tok-1', { now: t0 + 50 })
  assert.equal(c1.recorded, true)
  assert.equal(c1.duplicate, false)
  assert.equal(gate.hasCommittedSession(vmA, 'sess-1', t0 + 55), true)
  const c1Again = await gate.commitReservationAsync('tok-1', { vm: vmA, sessionId: 'sess-1', now: t0 + 60 })
  assert.equal(c1Again.recorded, false)
  assert.equal(c1Again.duplicate, true)

  // Reserve and commit sess-3 -> hits cap 2/2
  const r3 = await gate.tryReserveNewSessionAsync({ vm: vmA, sessionId: 'sess-3', leaseToken: 'tok-3', now: t0 + 70 })
  assert.equal(r3.ok, true)
  const c3 = await gate.commitReservationAsync('tok-3', { now: t0 + 80 })
  assert.equal(c3.recorded, true)
  assert.equal(c3.status.used, 2)
  assert.equal(c3.status.pending, 0)
  assert.equal(c3.status.blocked, true)

  // Already-committed session stays accepted even when capped
  assert.equal(gate.canAcceptNewSession(vmA, 'sess-1', t0 + 90).ok, true)
  assert.equal(gate.canAcceptNewSession(vmA, 'sess-4', t0 + 90).ok, false)

  // Simulate process restart: new gate hydrates persisted count from SQLite
  const restarted = createDailySessionGate({ config, db, pgPool })
  const hydrated = await restarted.hydrateAsync(t0 + 100)
  assert.equal(hydrated.loaded, 2)
  const statusAfterRestart = restarted.statusForVm(vmB, t0 + 100)
  assert.equal(statusAfterRestart.used, 2)
  assert.equal(statusAfterRestart.blocked, true)
  assert.equal(statusAfterRestart.day_key, '2026-12-01')
  assert.equal(statusAfterRestart.timezone, 'UTC')
})

test('DailySessionGate handles calendar-day rollover, DST transitions, mid-day timezone switch, and mid-day enable', async (t) => {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-dsg-tz-'))
  t.after(() => fs.rmSync(tmpDir, { recursive: true, force: true }))
  const fixture = await openTestDatabase()
  t.after(() => fixture.close())
  const { db, pgPool } = fixture

  // DST spring-forward in America/New_York: 2026-03-08 is a 23-hour day (05:00Z -> next day 04:00Z)
  const dstWin = resolveDayWindow(Date.parse('2026-03-08T12:00:00.000Z'), 'America/New_York')
  assert.equal(dstWin.dayKey, '2026-03-08')
  assert.equal(dstWin.resetAtMs - dstWin.dayStartMs, 23 * 3600_000)

  const vm = { id: 'vm-tz', claude: { account_uuid: 'acc-tz', subscription_type: 'pro' } }
  // Global disabled -> zero behavior change: skips hydrate and performs zero DB writes
  const gate = new DailySessionGate({
    config: { enabled: false, reset_timezone: 'UTC', tier_limits: { pro: 2 } },
    db,
    pgPool,
  })
  const tEarlyUtc = Date.parse('2026-12-01T10:00:00.000Z') // before 16:00Z (Shanghai midnight)
  const tLateUtc = Date.parse('2026-12-01T18:00:00.000Z') // after 16:00Z (Shanghai 2026-12-02 02:00)

  const disabledHydrate = await gate.hydrateAsync(tEarlyUtc)
  assert.equal(disabledHydrate.skipped, true)
  const disabledRes = await gate.tryReserveNewSessionAsync({
    vm,
    sessionId: 's-off',
    leaseToken: 'lt-off',
    now: tEarlyUtc,
  })
  assert.equal(disabledRes.tracked, false)
  const disabledCommit = await gate.commitReservationAsync('lt-off', { vm, sessionId: 's-off', now: tEarlyUtc })
  assert.equal(disabledCommit.recorded, false)
  assert.equal(db.prepare('SELECT COUNT(*) AS c FROM vm_daily_session_creations').get().c, 0)
  const offStatus = gate.statusForVm(vm, tEarlyUtc + 1000)
  assert.equal(offStatus.used, 0)
  assert.equal(offStatus.active, false)
  assert.equal(offStatus.blocked, false)

  // Enable gate -> records s-early & s-late in UTC, hits 2/2 cap
  await gate.reloadConfigAsync({ enabled: true, reset_timezone: 'UTC', tier_limits: { pro: 2 } }, tEarlyUtc)
  await gate.tryReserveNewSessionAsync({ vm, sessionId: 's-early', leaseToken: 'lt-1', now: tEarlyUtc })
  await gate.commitReservationAsync('lt-1', { now: tEarlyUtc })
  await gate.tryReserveNewSessionAsync({ vm, sessionId: 's-late', leaseToken: 'lt-2', now: tLateUtc })
  await gate.commitReservationAsync('lt-2', { now: tLateUtc })
  assert.equal(gate.statusForVm(vm, tLateUtc + 2000).blocked, true)

  // Switch timezone mid-day to Asia/Shanghai at 18:00Z (= 2026-12-02 02:00+08:00, dayStart = 16:00Z)
  // Only s-late (18:00Z) falls inside Shanghai's 2026-12-02 window; s-early (10:00Z) drops out!
  const reloaded = await gate.reloadConfigAsync(
    { enabled: true, reset_timezone: 'Asia/Shanghai', tier_limits: { pro: 2 } },
    tLateUtc + 3000,
  )
  assert.equal(reloaded.timezoneChanged, true)
  const shStatus = gate.statusForVm(vm, tLateUtc + 3000)
  assert.equal(shStatus.day_key, '2026-12-02')
  assert.equal(shStatus.timezone, 'Asia/Shanghai')
  assert.equal(shStatus.used, 1)
  assert.equal(shStatus.remaining, 1)
  assert.equal(shStatus.blocked, false)

  // Switch back to UTC -> re-hydrates s-early from PostgreSQL so used becomes 2 again!
  await gate.reloadConfigAsync({ enabled: true, reset_timezone: 'UTC', tier_limits: { pro: 2 } }, tLateUtc + 4000)
  assert.equal(gate.statusForVm(vm, tLateUtc + 4000).used, 2)
  assert.equal(gate.statusForVm(vm, tLateUtc + 4000).blocked, true)

  // Rollover into next UTC day clears in-memory count and opportunistically prunes >7d rows
  const oldRowMs = tEarlyUtc - 10 * 86_400_000
  db.prepare(
    'INSERT INTO vm_daily_session_creations (platform, account_key, day_key, session_id, vm_id, created_at) VALUES (?, ?, ?, ?, ?, ?)',
  ).run(DAILY_SESSION_PLATFORM_ANTHROPIC, 'acc-tz', '2026-11-21', 's-old', 'vm-tz', oldRowMs)

  const nextDayMs = Date.parse('2026-12-02T00:00:05.000Z')
  const nextStatus = gate.statusForVm(vm, nextDayMs)
  assert.equal(nextStatus.day_key, '2026-12-02')
  assert.equal(nextStatus.used, 0)
  assert.equal(nextStatus.blocked, false)
  const remaining = () =>
    db.prepare("SELECT COUNT(*) AS c FROM vm_daily_session_creations WHERE session_id = 's-old'").get().c
  const deadline = Date.now() + 3000
  while (remaining() && Date.now() < deadline) await new Promise((resolve) => setTimeout(resolve, 20))
  assert.equal(remaining(), 0, 'rollover should opportunistically prune rows older than retention window')
})

test('DailySessionGateRepo PG async mode executes non-blocking pgPool queries with zero sync db.prepare calls', async () => {
  const queries = []
  let prepareCalls = 0
  const fakeSyncDb = {
    engine: 'postgres',
    prepare() {
      prepareCalls += 1
      throw new Error('sync db.prepare must never be called in PG async mode')
    },
  }
  const fakePgPool = {
    async query(sql, params) {
      queries.push({ sql: String(sql), params })
      if (/^SELECT /i.test(String(sql))) {
        return {
          rows: [
            {
              platform: 'anthropic',
              account_key: 'acc-pg',
              day_key: '2026-12-01',
              session_id: 'pg-s1',
              vm_id: 'vm-pg',
              created_at: String(Date.parse('2026-12-01T08:00:00.000Z')),
            },
          ],
        }
      }
      return { rows: [], rowCount: 1 }
    },
  }

  const repo = new DailySessionGateRepo({ db: fakeSyncDb, pgPool: fakePgPool })
  assert.equal(repo.isPgAsyncMode, true)
  assert.deepEqual(
    repo.listSince('anthropic', 0),
    [],
    'sync listSince returns [] in PG mode without touching sync bridge',
  )

  const gate = new DailySessionGate({
    config: { enabled: true, reset_timezone: 'UTC', tier_limits: { pro: 2 } },
    repo,
  })
  const tNow = Date.parse('2026-12-01T12:00:00.000Z')
  const hydrated = await gate.hydrateAsync(tNow)
  assert.equal(hydrated.loaded, 1)

  const vm = { id: 'vm-pg', claude: { account_uuid: 'acc-pg', subscription_type: 'pro' } }
  assert.equal(gate.statusForVm(vm, tNow).used, 1)

  gate.tryReserveNewSession({ vm, sessionId: 'pg-s2', leaseToken: 'pg-tok-2', now: tNow })
  gate.commitReservation('pg-tok-2', { now: tNow })
  await new Promise((resolve) => setImmediate(resolve))

  assert.equal(prepareCalls, 0, 'PG hot path must have zero sync db.prepare / Atomics.wait calls')
  assert.ok(queries.some((q) => /ON CONFLICT \(platform, account_key, day_key, session_id\) DO NOTHING/i.test(q.sql)))
  assert.equal(gate.statusForVm(vm, tNow).blocked, true)
})

test('DailySessionGate releases concurrent duplicate-session pending reservations without leaking blocked state', () => {
  const t0 = Date.parse('2026-12-01T10:00:00.000Z')
  const vm = { id: 'vm-dup', claude: { account_uuid: 'acc-dup', subscription_type: 'pro' } }
  const gate = createDailySessionGate({
    config: {
      enabled: true,
      reset_timezone: 'UTC',
      tier_limits: { default: 0, pro: 1, max_5x: 0, max_20x: 0, team: 0, enterprise: 0 },
    },
  })

  // Two concurrent requests reserve the same uncommitted sessionId
  const r1 = gate.tryReserveNewSession({ vm, sessionId: 'sess-dup', leaseToken: 'tok-dup-1', now: t0 })
  assert.equal(r1.ok, true)
  assert.equal(r1.reserved, true)
  assert.equal(r1.duplicate, false)
  assert.equal(r1.tracked, true)
  assert.equal(r1.status.pending, 1)
  assert.equal(r1.status.blocked, true)

  const r2 = gate.tryReserveNewSession({ vm, sessionId: 'sess-dup', leaseToken: 'tok-dup-2', now: t0 + 10 })
  assert.equal(r2.ok, true)
  assert.equal(r2.reserved, false)
  assert.equal(r2.duplicate, true)
  assert.equal(r2.tracked, true)
  assert.equal(r2.status.pending, 1)
  assert.equal(r2.status.blocked, true)

  // First fails pre-commit: second is still pending, so pending stays 1
  const rel1 = gate.releaseReservation('tok-dup-1', t0 + 20)
  assert.equal(rel1.released, true)
  assert.equal(rel1.uncapped, false)
  assert.equal(gate.statusForVm(vm, t0 + 25).pending, 1)
  assert.equal(gate.statusForVm(vm, t0 + 25).blocked, true)

  // Second ALSO fails pre-commit: releasing tok-dup-2 frees the slot completely
  const rel2 = gate.releaseReservation('tok-dup-2', t0 + 30)
  assert.equal(rel2.released, true)
  assert.equal(rel2.uncapped, true)
  const finalStatus = gate.statusForVm(vm, t0 + 35)
  assert.equal(finalStatus.pending, 0)
  assert.equal(finalStatus.used, 0)
  assert.equal(finalStatus.blocked, false)

  // Committing one concurrent duplicate token cleans up sibling pending tokens
  gate.tryReserveNewSession({ vm, sessionId: 'sess-dup-commit', leaseToken: 'tok-c1', now: t0 + 40 })
  gate.tryReserveNewSession({ vm, sessionId: 'sess-dup-commit', leaseToken: 'tok-c2', now: t0 + 45 })
  const committed = gate.commitReservation('tok-c1', { now: t0 + 50 })
  assert.equal(committed.recorded, true)
  assert.equal(gate.releaseReservation('tok-c2', t0 + 55).released, false)
  assert.equal(gate.statusForVm(vm, t0 + 60).pending, 0)
  assert.equal(gate.statusForVm(vm, t0 + 60).used, 1)
})

test('DailySessionGate cross-process PostgreSQL cap enforcement prevents over-issuance across two instances', async (t) => {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-dsg-xproc-'))
  t.after(() => fs.rmSync(tmpDir, { recursive: true, force: true }))
  const fixture = await openTestDatabase()
  t.after(() => fixture.close())
  const { db, pgPool } = fixture

  const t0 = Date.parse('2026-12-01T10:00:00.000Z')
  const vm = { id: 'vm-x', claude: { account_uuid: 'acc-x', subscription_type: 'pro' } }
  const config = { enabled: true, reset_timezone: 'UTC', tier_limits: { pro: 1 } }

  const gateA = createDailySessionGate({ config, db, pgPool })
  const gateB = createDailySessionGate({ config, db, pgPool })
  await gateA.hydrateAsync(t0)
  await gateB.hydrateAsync(t0)

  // Gate A reserves s1 -> Gate B must immediately see shared pending reservation and reject s2
  const rA = await gateA.tryReserveNewSessionAsync({ vm, sessionId: 's1', leaseToken: 'tok-a', now: t0 })
  assert.equal(rA.ok, true)
  const rBWhilePending = await gateB.tryReserveNewSessionAsync({
    vm,
    sessionId: 's2',
    leaseToken: 'tok-b',
    now: t0 + 10,
  })
  assert.equal(rBWhilePending.ok, false)
  assert.equal(rBWhilePending.reason, 'daily_session_limit')

  // Gate A commits s1 -> Gate B still cannot reserve OR directly commit s2
  const cA = await gateA.commitReservationAsync('tok-a', { now: t0 + 20 })
  assert.equal(cA.recorded, true)
  const rBAfterCommit = await gateB.tryReserveNewSessionAsync({
    vm,
    sessionId: 's2',
    leaseToken: 'tok-b2',
    now: t0 + 30,
  })
  assert.equal(rBAfterCommit.ok, false)
  const cBDirect = await gateB.commitReservationAsync('tok-b2', { vm, sessionId: 's2', now: t0 + 40 })
  assert.equal(cBDirect.recorded, false)
  assert.equal(cBDirect.rejected, true)
  assert.equal(db.prepare('SELECT COUNT(*) AS c FROM vm_daily_session_creations').get().c, 1)
  assert.equal(rBAfterCommit.status.used, 1)
  await gateB.hydrateAsync(t0 + 50)
  assert.equal(gateB.statusForVm(vm, t0 + 50).used, 1)
  assert.equal(gateB.statusForVm(vm, t0 + 50).blocked, true)
})

test('DailySessionGate keeps live in-flight reservations past 180s and across midnight, and re-checks cap on commit', async (t) => {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-dsg-inflight-'))
  t.after(() => fs.rmSync(tmpDir, { recursive: true, force: true }))
  const fixture = await openTestDatabase()
  t.after(() => fixture.close())
  const { db, pgPool } = fixture

  const vm = { id: 'vm-inf', claude: { account_uuid: 'acc-inf', subscription_type: 'pro' } }
  const config = { enabled: true, reset_timezone: 'UTC', tier_limits: { pro: 1 } }

  // 1. Live in-flight reservation does NOT expire at 180_001ms or 600_001ms
  const gate = createDailySessionGate({ config, db, pgPool })
  const t0 = Date.parse('2026-12-01T10:00:00.000Z')
  assert.equal((await gate.tryReserveNewSessionAsync({ vm, sessionId: 's1', leaseToken: 'tok-1', now: t0 })).ok, true)
  assert.equal(
    (await gate.tryReserveNewSessionAsync({ vm, sessionId: 's2', leaseToken: 'tok-2', now: t0 + 180_001 })).ok,
    false,
  )
  assert.equal(
    (await gate.tryReserveNewSessionAsync({ vm, sessionId: 's2', leaseToken: 'tok-2', now: t0 + 600_001 })).ok,
    false,
  )
  assert.equal((await gate.releaseReservationAsync('tok-1', t0 + 600_010)).released, true)

  // 2. Reservation acquired at 23:59:30 stays accounted across midnight (00:00:01) so s2 cannot over-issue
  const tPreMidnight = Date.parse('2026-12-01T23:59:30.000Z')
  const tPostMidnight = Date.parse('2026-12-02T00:00:01.000Z')
  assert.equal(
    (await gate.tryReserveNewSessionAsync({ vm, sessionId: 's-mid-1', leaseToken: 'tok-m1', now: tPreMidnight })).ok,
    true,
  )
  const rMid2 = await gate.tryReserveNewSessionAsync({
    vm,
    sessionId: 's-mid-2',
    leaseToken: 'tok-m2',
    now: tPostMidnight,
  })
  assert.equal(rMid2.ok, false)
  assert.equal(rMid2.reason, 'daily_session_limit')
  assert.equal((await gate.commitReservationAsync('tok-m1', { now: tPostMidnight + 1_000 })).recorded, true)
  assert.equal(gate.statusForVm(vm, tPostMidnight + 2_000).used, 1)

  // 3. Even with an explicit short pendingTtlMs, commitReservation re-checks cap and refuses used=2
  const ttlGate = createDailySessionGate({ config, db, pgPool, pendingTtlMs: 5_000 })
  const tNextDay = Date.parse('2026-12-03T10:00:00.000Z')
  assert.equal(
    (await ttlGate.tryReserveNewSessionAsync({ vm, sessionId: 's-ttl-1', leaseToken: 'tok-ttl-1', now: tNextDay })).ok,
    true,
  )
  // After explicit 5s TTL expires, s-ttl-2 takes the slot and commits
  assert.equal(
    (
      await ttlGate.tryReserveNewSessionAsync({
        vm,
        sessionId: 's-ttl-2',
        leaseToken: 'tok-ttl-2',
        now: tNextDay + 6_000,
      })
    ).ok,
    true,
  )
  assert.equal((await ttlGate.commitReservationAsync('tok-ttl-2', { now: tNextDay + 6_100 })).recorded, true)
  // Late commit from expired tok-ttl-1 must be REJECTED by commit cap re-check
  const lateCommit = await ttlGate.commitReservationAsync('tok-ttl-1', {
    vm,
    sessionId: 's-ttl-1',
    now: tNextDay + 6_200,
  })
  assert.equal(lateCommit.recorded, false)
  assert.equal(lateCommit.rejected, true)
  assert.equal(ttlGate.statusForVm(vm, tNextDay + 6_300).used, 1)
})

test('DailySessionGate PG timezone hot-switch blocks admission until async hydrate finishes, and surfaces PG write/hydrate failures', async () => {
  const vm = { id: 'vm-pg-tz', claude: { account_uuid: 'acc-pg-tz', subscription_type: 'pro' } }
  const tEarly = Date.parse('2026-12-01T10:00:00.000Z')
  const tLate = Date.parse('2026-12-01T18:00:00.000Z')

  let releaseHydrate = null
  let failInsert = false
  let failHydrate = false
  const rows = [
    {
      platform: 'anthropic',
      account_key: 'acc-pg-tz',
      day_key: '2026-12-01',
      session_id: 's-early',
      vm_id: 'vm-pg-tz',
      created_at: String(tEarly),
    },
    {
      platform: 'anthropic',
      account_key: 'acc-pg-tz',
      day_key: '2026-12-01',
      session_id: 's-late',
      vm_id: 'vm-pg-tz',
      created_at: String(tLate),
    },
  ]
  const errors = []
  const fakePgPool = {
    async query(sql, params) {
      const q = String(sql)
      if (/^SELECT /i.test(q)) {
        if (failHydrate) throw new Error('pg_select_boom')
        if (releaseHydrate) {
          await new Promise((resolve) => {
            const fn = releaseHydrate
            releaseHydrate = null
            fn(resolve)
          })
        }
        const since = Number(params[1] || 0)
        return { rows: rows.filter((r) => Number(r.created_at) >= since) }
      }
      if (/^INSERT /i.test(q)) {
        if (failInsert) throw new Error('pg_insert_conn_lost')
        rows.push({
          platform: params[0],
          account_key: params[1],
          day_key: params[2],
          session_id: params[3],
          vm_id: params[4],
          created_at: String(params[5]),
        })
        return { rows: [], rowCount: 1 }
      }
      return { rows: [], rowCount: 0 }
    },
  }

  const gate = new DailySessionGate({
    config: { enabled: true, reset_timezone: 'Asia/Shanghai', tier_limits: { pro: 2 } },
    pgPool: fakePgPool,
    onError: (op, err) => errors.push({ op, msg: err?.message }),
  })
  await gate.hydrateAsync(tLate)
  assert.equal(gate.statusForVm(vm, tLate).used, 1)

  // Hot-switch timezone Shanghai -> UTC at 18:00Z with delayed PG hydrate
  let unblockHydrate = null
  releaseHydrate = (resolve) => {
    unblockHydrate = resolve
  }
  gate.reloadConfig({ enabled: true, reset_timezone: 'UTC', tier_limits: { pro: 2 } }, tLate + 1_000)
  assert.equal(gate.isHydrating, true)

  // Sync attempt during hydration MUST fail closed (no admission gap!)
  const syncDuringHydrate = gate.tryReserveNewSession({
    vm,
    sessionId: 's-gap',
    leaseToken: 'tok-gap',
    now: tLate + 1_100,
  })
  assert.equal(syncDuringHydrate.ok, false)
  assert.equal(syncDuringHydrate.reason, 'daily_session_gate_hydrating')

  // Async attempt awaits whenReady(), sees hydrated used=2 (s-early + s-late), and rejects with daily_session_limit!
  const asyncAttempt = gate.tryReserveNewSessionAsync({
    vm,
    sessionId: 's-gap-2',
    leaseToken: 'tok-gap-2',
    now: tLate + 1_200,
  })
  await new Promise((r) => setTimeout(r, 15))
  unblockHydrate?.()
  const asyncRes = await asyncAttempt
  assert.equal(asyncRes.ok, false)
  assert.equal(asyncRes.reason, 'daily_session_limit')
  assert.equal(gate.statusForVm(vm, tLate + 1_300).used, 2)

  // PG INSERT failure must NOT silently drop or permanently deduplicate the session
  gate.reloadConfig({ enabled: true, reset_timezone: 'UTC', tier_limits: { pro: 3 } }, tLate + 2_000)
  failInsert = true
  const r3 = await gate.tryReserveNewSessionAsync({
    vm,
    sessionId: 's-pg-retry',
    leaseToken: 'tok-r3',
    now: tLate + 2_100,
  })
  assert.equal(r3.ok, true)
  const failedCommit = await gate.commitReservationAsync('tok-r3', { vm, sessionId: 's-pg-retry', now: tLate + 2_200 })
  assert.equal(failedCommit.recorded, false)
  assert.equal(failedCommit.persisted, false)
  assert.ok(failedCommit.error)
  assert.ok(errors.some((e) => e.msg === 'pg_insert_conn_lost'))
  assert.equal(gate.statusForVm(vm, tLate + 2_300).used, 2, 'failed PG insert must not claim used=3 in memory')

  // Retry after PG recovers persists cleanly!
  failInsert = false
  const retryCommit = await gate.commitReservationAsync('tok-r3-retry', {
    vm,
    sessionId: 's-pg-retry',
    now: tLate + 2_400,
  })
  assert.equal(retryCommit.recorded, true)
  assert.equal(retryCommit.persisted, true)
  assert.equal(gate.statusForVm(vm, tLate + 2_500).used, 3)

  // Hydrate failure must fail closed rather than silently serving an empty ledger
  failHydrate = true
  const failingGate = new DailySessionGate({
    config: { enabled: true, reset_timezone: 'UTC', tier_limits: { pro: 1 } },
    pgPool: fakePgPool,
    onError: (op, err) => errors.push({ op, msg: err?.message }),
  })
  await assert.rejects(() => failingGate.hydrateAsync(tLate), /pg_select_boom/)
  const deniedOnHydrateFail = await failingGate.tryReserveNewSessionAsync({
    vm,
    sessionId: 's-unhyd',
    leaseToken: 'tok-u',
    now: tLate,
  })
  assert.equal(deniedOnHydrateFail.ok, false)
  assert.equal(deniedOnHydrateFail.reason, 'daily_session_gate_unavailable')
})

test('DailySessionGate cross-day resume & shouldGateSchedulerLease parent_session_id security guard', async (t) => {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-dsg-xday-'))
  t.after(() => fs.rmSync(tmpDir, { recursive: true, force: true }))
  const fixture = await openTestDatabase()
  t.after(() => fixture.close())
  const { db, pgPool } = fixture

  const vm = { id: 'vm-xd', claude: { account_uuid: 'acc-xd', subscription_type: 'pro' } }
  const config = { enabled: true, reset_timezone: 'UTC', tier_limits: { pro: 1 } }
  const day1 = Date.parse('2026-12-01T10:00:00.000Z')
  const day2 = Date.parse('2026-12-02T10:00:00.000Z')

  const g1 = createDailySessionGate({ config, db, pgPool })
  await g1.hydrateAsync(day1)
  assert.equal(
    (await g1.tryReserveNewSessionAsync({ vm, sessionId: 'old-session', leaseToken: 'tok-d1', now: day1 })).ok,
    true,
  )
  assert.equal((await g1.commitReservationAsync('tok-d1', { now: day1 })).recorded, true)

  // Restart on Day 2 and fill Day 2 cap (1/1) with a new session
  const g2 = createDailySessionGate({ config, db, pgPool })
  await g2.hydrateAsync(day2)
  assert.equal(
    (await g2.tryReserveNewSessionAsync({ vm, sessionId: 'day2-session', leaseToken: 'tok-d2', now: day2 })).ok,
    true,
  )
  assert.equal((await g2.commitReservationAsync('tok-d2', { now: day2 })).recorded, true)
  assert.equal(g2.statusForVm(vm, day2 + 100).blocked, true)

  // Resuming yesterday's committed session MUST be allowed without consuming today's quota
  assert.equal(g2.hasCommittedSession(vm, 'old-session', day2 + 200), true)
  assert.equal(g2.canAcceptNewSession(vm, 'old-session', day2 + 200).ok, true)
  const resumeRes = await g2.tryReserveNewSessionAsync({
    vm,
    sessionId: 'old-session',
    leaseToken: 'tok-resume',
    now: day2 + 200,
  })
  assert.equal(resumeRes.ok, true)
  assert.equal(resumeRes.reserved, false)
  assert.equal(g2.statusForVm(vm, day2 + 300).used, 1)

  // Brand-new session on Day 2 is still blocked
  assert.equal(g2.canAcceptNewSession(vm, 'brand-new-day2', day2 + 300).ok, false)

  // Security (M1 & M2): caller-supplied parent_session_id (even with live parent stick) and
  // arbitrary short prompts (`is_ephemeral_probe`) MUST still be governed by the daily session gate!
  assert.equal(
    shouldGateSchedulerLease(
      { session_id: 's-forged', parent_session_id: 'fake-parent' },
      { selected_node: { node_type: 'claude_vm' }, explain: { affinity: { why: 'load_balanced' } } },
    ),
    true,
    'forged parent_session_id on fresh placement must still be gated',
  )
  assert.equal(
    shouldGateSchedulerLease(
      { session_id: 's-new-sub', parent_session_id: 'real-parent' },
      { selected_node: { node_type: 'claude_vm' }, explain: { affinity: { why: 'subagent_follow_parent' } } },
    ),
    true,
    'caller-supplied parent_session_id with a brand-new session_id must NOT bypass daily session gate',
  )
  assert.equal(
    shouldGateSchedulerLease(
      { session_id: 's-short-prompt', is_ephemeral_probe: true },
      { selected_node: { node_type: 'claude_vm' }, explain: { affinity: { why: 'tier_ranked' } } },
    ),
    true,
    'arbitrary short prompt (is_ephemeral_probe) must NOT bypass daily session gate',
  )
  assert.equal(
    shouldGateSchedulerLease(
      { session_id: 's-short-parent', is_ephemeral_probe: true, parent_session_id: 'real-parent' },
      { selected_node: { node_type: 'claude_vm' }, explain: { affinity: { why: 'ephemeral_follow_session' } } },
    ),
    true,
    'ephemeral_follow_session via caller-supplied parent_session_id with a new session_id must still be gated',
  )
  assert.equal(
    shouldGateSchedulerLease(
      { session_id: 's-own-session', is_ephemeral_probe: true },
      { selected_node: { node_type: 'claude_vm' }, explain: { affinity: { why: 'ephemeral_follow_session' } } },
    ),
    false,
    'seatless probe following its own live session pin (no parent_session_id) remains exempt',
  )
  assert.equal(
    shouldGateSchedulerLease(
      { session_id: 's-admin-diag', is_admin_diagnostic: true },
      { selected_node: { node_type: 'claude_vm' }, explain: { affinity: { why: 'tier_ranked' } } },
    ),
    false,
    'genuine admin diagnostic requests remain exempt',
  )
})

test('DailySessionGate hydration failure auto-recovers with backoff and fires onHydrated once DB recovers', async (t) => {
  const vm = { id: 'vm-rec', claude: { account_uuid: 'acc-rec', subscription_type: 'pro' } }
  let dbDown = true
  let listCalls = 0
  const hydratedEvents = []

  const fakePgPool = {
    async query(sql) {
      if (String(sql).includes('FROM vm_daily_session_creations')) {
        listCalls += 1
        if (dbDown) throw new Error('pg_temp_outage')
        return { rows: [] }
      }
      return { rows: [], rowCount: 0 }
    },
  }

  const gate = new DailySessionGate({
    config: { enabled: true, reset_timezone: 'UTC', tier_limits: { pro: 1 } },
    pgPool: fakePgPool,
    hydrateRetryBackoffMs: [25, 25, 50],
    onError: () => {},
    onHydrated: (res) => hydratedEvents.push(res),
  })
  t.after(() => gate.close())

  await assert.rejects(() => gate.hydrateAsync(), /pg_temp_outage/)
  const degradedStatus = gate.statusForVm(vm)
  assert.equal(degradedStatus.blocked, true)
  assert.equal(degradedStatus.degraded, true)
  assert.equal(gate.hydrationError?.message, 'pg_temp_outage')

  // DB recovers; backoff timer automatically re-hydrates, clears degraded/blocked, and invokes onHydrated.
  dbDown = false
  const deadline = Date.now() + 2_000
  while (gate.hydrationError && Date.now() < deadline) {
    await new Promise((r) => setTimeout(r, 15))
  }
  assert.equal(gate.hydrationError, null, 'hydrationError must clear automatically after DB recovery')
  assert.ok(listCalls >= 2, `expected retry hydration call, got ${listCalls}`)
  assert.equal(hydratedEvents.length, 1, 'onHydrated must fire once upon recovery')
  const recoveredStatus = gate.statusForVm(vm)
  assert.equal(recoveredStatus.degraded, undefined)
  assert.equal(recoveredStatus.blocked, false)
  assert.equal(recoveredStatus.remaining, 1)
})
