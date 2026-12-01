import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { AccountQuota } from '../../src/lib/pool/account-quota.mjs'
import { createDatabase } from '../../src/lib/db/database.mjs'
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
  validateDailySessionGatePatch,
} from '../../src/lib/pool/daily-session-gate.mjs'
import {
  applyVmQuotaConfig,
  applyVmQuotaPolicy,
  parseVmQuotaOverride,
  vmQuotaOverrideOf,
  vmQuotaView,
} from '../../src/lib/pool/vm-quota-override.mjs'

function quota() {
  return new AccountQuota({
    dataDir: fs.mkdtempSync(path.join(os.tmpdir(), 'kin-vm-quota-')),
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

test('VM 5h threshold override only moves that VM gate', () => {
  const q = quota()
  q.setVmQuotaOverride('vm-a', { limit_5h: 0.95 })
  setUtil(q, 'acc-a', 0.9)
  setUtil(q, 'acc-b', 0.9)
  assert.equal(q.canAccept('acc-a').ok, true)
  assert.equal(q.canAccept('acc-b').reason, 'quota_5h_safety')
})

test('VM block switch off lets the slot run past its threshold; clearing restores global', () => {
  const q = quota()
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

  // Global disabled -> disabled unless per-VM positive override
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

test('DailySessionGate enforces concurrency reservations, pre-commit release, idempotent commit, shared account_uuid, and SQLite restart hydration', (t) => {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-dsg-'))
  t.after(() => fs.rmSync(tmpDir, { recursive: true, force: true }))
  const db = createDatabase({ dbPath: path.join(tmpDir, 'kin.db') })
  t.after(() => db.close())

  const t0 = Date.parse('2026-12-01T10:00:00.000Z')
  const vmA = { id: 'vm-a', claude: { account_uuid: 'acc-shared', subscription_type: 'pro' } }
  const vmB = { id: 'vm-b', claude: { account_uuid: 'acc-shared', subscription_type: 'pro' } }
  const codexVm = { id: 'vm-codex', kind: 'codex' }

  const config = {
    enabled: true,
    reset_timezone: 'UTC',
    tier_limits: { default: 0, pro: 2, max_5x: 0, max_20x: 0, team: 0, enterprise: 0 },
  }
  const gate = createDailySessionGate({ config, db })
  gate.hydrate(t0)

  // Reserve 2 concurrent sessions across two VMs sharing the same account_uuid
  const r1 = gate.tryReserveNewSession({ vm: vmA, sessionId: 'sess-1', leaseToken: 'tok-1', now: t0 })
  assert.equal(r1.ok, true)
  assert.equal(r1.reserved, true)
  assert.equal(r1.newlyCapped, false)
  assert.equal(r1.status.pending, 1)
  assert.equal(r1.status.remaining, 1)

  // Duplicate sessionId on another token must not consume a second slot
  const r1Dup = gate.tryReserveNewSession({ vm: vmB, sessionId: 'sess-1', leaseToken: 'tok-1b', now: t0 + 10 })
  assert.equal(r1Dup.ok, true)
  assert.equal(r1Dup.duplicate, true)
  assert.equal(r1Dup.status.pending, 1)

  const r2 = gate.tryReserveNewSession({ vm: vmB, sessionId: 'sess-2', leaseToken: 'tok-2', now: t0 + 20 })
  assert.equal(r2.ok, true)
  assert.equal(r2.newlyCapped, true)
  assert.equal(r2.status.pending, 2)
  assert.equal(r2.status.remaining, 0)
  assert.equal(r2.status.blocked, true)
  assert.equal(gate.isVmNewSessionsBlocked(vmA, t0 + 25), true)

  // 3rd concurrent new session is rejected while 2 are pending
  const r3Blocked = gate.tryReserveNewSession({ vm: vmA, sessionId: 'sess-3', leaseToken: 'tok-3', now: t0 + 30 })
  assert.equal(r3Blocked.ok, false)
  assert.equal(r3Blocked.reason, 'daily_session_limit')

  // Codex VM is never blocked or counted
  assert.equal(
    gate.tryReserveNewSession({ vm: codexVm, sessionId: 'sess-c', leaseToken: 'tok-c', now: t0 + 35 }).ok,
    true,
  )
  assert.equal(gate.statusForVm(codexVm, t0 + 35).source, 'unsupported')

  // Pre-commit failure releases reservation without counting and unblocks
  const rel = gate.releaseReservation('tok-2', t0 + 40)
  assert.equal(rel.released, true)
  assert.equal(rel.uncapped, true)
  assert.equal(gate.statusForVm(vmA, t0 + 45).pending, 1)
  assert.equal(gate.statusForVm(vmA, t0 + 45).blocked, false)

  // Commit sess-1 (idempotent: second commit is a no-op)
  const c1 = gate.commitReservation('tok-1', { now: t0 + 50 })
  assert.equal(c1.recorded, true)
  assert.equal(c1.duplicate, false)
  assert.equal(gate.hasCommittedSession(vmA, 'sess-1', t0 + 55), true)
  const c1Again = gate.commitReservation('tok-1', { vm: vmA, sessionId: 'sess-1', now: t0 + 60 })
  assert.equal(c1Again.recorded, false)
  assert.equal(c1Again.duplicate, true)

  // Reserve and commit sess-3 -> hits cap 2/2
  const r3 = gate.tryReserveNewSession({ vm: vmA, sessionId: 'sess-3', leaseToken: 'tok-3', now: t0 + 70 })
  assert.equal(r3.ok, true)
  const c3 = gate.commitReservation('tok-3', { now: t0 + 80 })
  assert.equal(c3.recorded, true)
  assert.equal(c3.status.used, 2)
  assert.equal(c3.status.pending, 0)
  assert.equal(c3.status.blocked, true)

  // Already-committed session stays accepted even when capped
  assert.equal(gate.canAcceptNewSession(vmA, 'sess-1', t0 + 90).ok, true)
  assert.equal(gate.canAcceptNewSession(vmA, 'sess-4', t0 + 90).ok, false)

  // Simulate process restart: new gate hydrates persisted count from SQLite
  const restarted = createDailySessionGate({ config, db })
  const hydrated = restarted.hydrate(t0 + 100)
  assert.equal(hydrated.loaded, 2)
  const statusAfterRestart = restarted.statusForVm(vmB, t0 + 100)
  assert.equal(statusAfterRestart.used, 2)
  assert.equal(statusAfterRestart.blocked, true)
  assert.equal(statusAfterRestart.day_key, '2026-12-01')
  assert.equal(statusAfterRestart.timezone, 'UTC')
})

test('DailySessionGate handles calendar-day rollover, DST transitions, mid-day timezone switch, and mid-day enable', (t) => {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-dsg-tz-'))
  t.after(() => fs.rmSync(tmpDir, { recursive: true, force: true }))
  const db = createDatabase({ dbPath: path.join(tmpDir, 'kin.db') })
  t.after(() => db.close())

  // DST spring-forward in America/New_York: 2026-03-08 is a 23-hour day (05:00Z -> next day 04:00Z)
  const dstWin = resolveDayWindow(Date.parse('2026-03-08T12:00:00.000Z'), 'America/New_York')
  assert.equal(dstWin.dayKey, '2026-03-08')
  assert.equal(dstWin.resetAtMs - dstWin.dayStartMs, 23 * 3600_000)

  const vm = { id: 'vm-tz', claude: { account_uuid: 'acc-tz', subscription_type: 'pro' } }
  // Start with gate disabled -> commits must still be tracked for observability & mid-day enable
  const gate = new DailySessionGate({
    config: { enabled: false, reset_timezone: 'UTC', tier_limits: { pro: 2 } },
    db,
  })
  const tEarlyUtc = Date.parse('2026-12-01T10:00:00.000Z') // before 16:00Z (Shanghai midnight)
  const tLateUtc = Date.parse('2026-12-01T18:00:00.000Z') // after 16:00Z (Shanghai 2026-12-02 02:00)

  gate.tryReserveNewSession({ vm, sessionId: 's-early', leaseToken: 'lt-1', now: tEarlyUtc })
  gate.commitReservation('lt-1', { now: tEarlyUtc })
  gate.tryReserveNewSession({ vm, sessionId: 's-late', leaseToken: 'lt-2', now: tLateUtc })
  gate.commitReservation('lt-2', { now: tLateUtc })

  // Still disabled -> used=2, blocked=false
  const offStatus = gate.statusForVm(vm, tLateUtc + 1000)
  assert.equal(offStatus.used, 2)
  assert.equal(offStatus.active, false)
  assert.equal(offStatus.blocked, false)

  // Enable mid-day -> immediately blocked because 2 sessions were already created today in UTC
  gate.reloadConfig({ enabled: true, reset_timezone: 'UTC', tier_limits: { pro: 2 } }, tLateUtc + 2000)
  assert.equal(gate.statusForVm(vm, tLateUtc + 2000).blocked, true)

  // Switch timezone mid-day to Asia/Shanghai at 18:00Z (= 2026-12-02 02:00+08:00, dayStart = 16:00Z)
  // Only s-late (18:00Z) falls inside Shanghai's 2026-12-02 window; s-early (10:00Z) drops out!
  const reloaded = gate.reloadConfig(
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

  // Switch back to UTC -> re-hydrates s-early from SQLite DB so used becomes 2 again!
  gate.reloadConfig({ enabled: true, reset_timezone: 'UTC', tier_limits: { pro: 2 } }, tLateUtc + 4000)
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
  const oldRowCount = db
    .prepare("SELECT COUNT(*) AS c FROM vm_daily_session_creations WHERE session_id = 's-old'")
    .get().c
  assert.equal(oldRowCount, 0, 'rollover should opportunistically prune rows older than retention window')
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
