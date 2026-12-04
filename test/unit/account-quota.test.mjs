import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { AccountQuota, extraHeadersFromLimitError } from '../../src/lib/pool/account-quota.mjs'
import { parseResetMs } from '../../src/lib/pool/quota-window.mjs'
import { tierFromFableAttempts } from '../../src/lib/oauth/crs-usage-probe.mjs'

function tmpDir() {
  return fs.mkdtempSync(path.join(os.tmpdir(), 'kin-quota-'))
}

test('ensure seeds account and is idempotent', () => {
  const q = new AccountQuota({
    dataDir: tmpDir(),
    config: {},
    accounts: [{ account_id: 'a1', vm_id: 'vm-1', email: 'a@x' }],
  })
  const acc = q.ensure({ account_id: 'a1' })
  assert.equal(acc.vm_id, 'vm-1')
  assert.equal(acc.email, 'a@x')
  assert.equal(acc.requests, 0)
  assert.equal(acc.unified['5h'].status, 'active')
})

test('a model entitlement rejection is persisted for that account and model', () => {
  const q = new AccountQuota({ dataDir: tmpDir(), config: {} })
  q.ensure({ account_id: 'a-denied' })
  q.markModelUnsupported('a-denied', 'claude-fable-5')
  const until = q.repo.get('a-denied').unified.model_denied_until['claude-fable-5']
  assert.ok(until > Date.now())
  assert.ok(until <= Date.now() + 60 * 60_000)
  q.clearModelUnsupported('a-denied', 'claude-fable-5')
  assert.equal(q.repo.get('a-denied').unified.model_denied_until['claude-fable-5'], undefined)
})

test('a Fable usage-credits rejection blocks Fable and leaves a panel marker until a success', () => {
  const q = new AccountQuota({ dataDir: tmpDir(), config: {} })
  q.ensure({ account_id: 'a-credits' })
  q.markFableCreditsRequired('a-credits', 'claude-fable-5-2', 60_000)
  const u = q.repo.get('a-credits').unified
  const key = u.fable_credits_required.model
  assert.ok(u.model_denied_until[key] > Date.now())
  assert.equal(Date.parse(u.fable_credits_required.until), u.model_denied_until[key])
  q.clearModelUnsupported('a-credits', 'claude-fable-5-2')
  const cleared = q.repo.get('a-credits').unified
  assert.equal(cleared.model_denied_until[key], undefined)
  assert.equal(cleared.fable_credits_required, undefined)
})

function futureReset(msFromNow) {
  return new Date(Date.now() + msFromNow).toISOString()
}

test('ingestHeaders updates unified windows + counters + allocations', () => {
  const q = new AccountQuota({ dataDir: tmpDir(), config: {} })
  q.ingestHeaders(
    'a2',
    {
      'anthropic-ratelimit-unified-5h-utilization': '0.42',
      'anthropic-ratelimit-unified-7d-utilization': '0.10',
      'anthropic-ratelimit-unified-5h-reset': futureReset(4 * 3600_000),
    },
    { input_tokens: 100, output_tokens: 20 },
  )
  const snap = q.snapshot()
  const acc = snap.accounts.find((a) => a.account_id === 'a2')
  assert.equal(acc.unified['5h'].utilization, 0.42)
  assert.equal(acc.unified['7d'].utilization, 0.1)
  assert.equal(acc.requests, 1)
  assert.equal(acc.tokens_in, 100)
  assert.equal(acc.tokens_out, 20)
  assert.equal(acc.recent_allocations.length, 1)
  assert.equal(acc.recent_allocations[0].util_5h, 0.42)
  assert.ok(acc.unified.headers.sampled_at)
})

test('ingestHeaders countRequest:false does not overwrite Extra with hello 0%', () => {
  const q = new AccountQuota({ dataDir: tmpDir(), config: {} })
  q.ingestHeaders('a-health', {
    'anthropic-ratelimit-unified-5h-utilization': '0.91',
    'anthropic-ratelimit-unified-5h-status': 'rejected',
    'anthropic-ratelimit-unified-5h-reset': futureReset(4 * 3600_000),
  })
  q.ingestHeaders(
    'a-health',
    {
      'anthropic-ratelimit-unified-5h-utilization': '0.18',
      'anthropic-ratelimit-unified-5h-status': 'allowed',
      'anthropic-ratelimit-unified-5h-reset': futureReset(4 * 3600_000),
    },
    { input_tokens: 40, output_tokens: 8 },
    { countRequest: false },
  )
  const acc = q.snapshot().accounts.find((a) => a.account_id === 'a-health')
  assert.equal(acc.unified.headers['5h'].utilization, 0.91)
  assert.equal(acc.unified.headers['5h'].status, 'rejected')
  assert.equal(acc.requests, 1)
  assert.equal(acc.tokens_in, 0)
  assert.equal(acc.recent_allocations.length, 1)
})

test('ingestHeaders accumulates cache tokens and mirrors the session window', () => {
  const q = new AccountQuota({ dataDir: tmpDir(), config: {} })
  const windows = []
  q.attachRuntimeRepo({ updateWindow: (accountId, patch) => windows.push({ accountId, ...patch }) })
  q.ingestHeaders(
    'a-cache',
    {
      'anthropic-ratelimit-unified-5h-utilization': '0.2',
      'anthropic-ratelimit-unified-5h-reset': '2026-08-19T20:00:00Z',
      'anthropic-ratelimit-unified-5h-status': 'allowed',
    },
    {
      input_tokens: 10,
      output_tokens: 5,
      cache_read_input_tokens: 3,
      cache_creation_input_tokens: 7,
    },
  )
  q.ingestHeaders('a-cache', {}, { input_tokens: 1, output_tokens: 1, cache_read_input_tokens: 2 })
  const acc = q.snapshot().accounts.find((a) => a.account_id === 'a-cache')
  assert.equal(acc.cache_read_tokens, 5)
  assert.equal(acc.cache_creation_tokens, 7)
  assert.equal(windows.length, 2)
  const end = Date.parse('2026-08-19T20:00:00Z')
  assert.equal(windows[0].sessionWindowEnd, end)
  assert.equal(windows[0].sessionWindowStart, end - 5 * 3600_000)
  assert.equal(windows[0].sessionWindowStatus, 'allowed')
})

test('ingestHeaders reads OpenAI prompt_tokens_details cache fields', () => {
  const q = new AccountQuota({ dataDir: tmpDir(), config: {} })
  q.ingestHeaders(
    'a-oa',
    {},
    {
      prompt_tokens: 20,
      completion_tokens: 4,
      prompt_tokens_details: { cached_tokens: 11, cache_creation_tokens: 3 },
    },
  )
  const acc = q.snapshot().accounts.find((a) => a.account_id === 'a-oa')
  assert.equal(acc.tokens_in, 6)
  assert.equal(acc.tokens_out, 4)
  assert.equal(acc.cache_read_tokens, 11)
  assert.equal(acc.cache_creation_tokens, 3)
})

test('test-chat last_probe does not overwrite a successful usage probe', () => {
  const q = new AccountQuota({ dataDir: tmpDir(), config: {} })
  q.recordLastProbe('a-keep', { ok: true, source: 'vm-oauth-usage' })
  q.recordLastProbe('a-keep', {
    ok: false,
    source: 'test-chat',
    error: 'OAuth access token has been revoked.',
  })
  const acc = q.repo.get('a-keep')
  assert.equal(acc.unified.last_probe.source, 'vm-oauth-usage')
  assert.equal(acc.unified.last_probe.ok, true)
})

test('canAccept blocks at safety ratio and records last_blocked', () => {
  const q = new AccountQuota({
    dataDir: tmpDir(),
    config: { quota: { safety_ratio: 0.95, block_on_5h: true, block_on_7d: true } },
  })
  q.ingestHeaders('a3', { 'anthropic-ratelimit-unified-5h-utilization': '0.96' })
  const gate = q.canAccept('a3')
  assert.equal(gate.ok, false)
  assert.equal(gate.reason, 'quota_5h_safety')
  const acc = q.snapshot().accounts.find((a) => a.account_id === 'a3')
  assert.equal(acc.last_blocked.window, '5h')
})

test('cli rate_limit_event blocks via status', () => {
  const q = new AccountQuota({ dataDir: tmpDir(), config: {} })
  q.ingestCliRateLimit('a4', { rateLimitType: 'five_hour', status: 'rejected', resetsAt: 1893456000 })
  const gate = q.canAccept('a4')
  assert.equal(gate.ok, false)
  assert.equal(gate.reason, 'quota_5h_cli')
})

test('official 26 percent does not trip the quota gate', () => {
  const q = new AccountQuota({
    dataDir: tmpDir(),
    config: { quota: { safety_ratio: 0.85, block_on_5h: true, block_on_7d: true } },
  })
  q.ingestHeaders('pct-26', {
    'anthropic-ratelimit-unified-5h-utilization': '26',
    'anthropic-ratelimit-unified-5h-status': 'rejected',
    'anthropic-ratelimit-unified-5h-reset': futureReset(4 * 3600_000),
  })
  const gate = q.canAccept('pct-26')
  assert.equal(gate.ok, true)
  assert.equal(q.headerUnderSafety(q.repo.get('pct-26')), true)
})

test('extraHeadersFromLimitError fills Extra 5h + reset from the text when wrap omits headers', () => {
  const now = Date.parse('2026-09-23T12:37:10Z')
  const filled = extraHeadersFromLimitError(
    "provider error: You've hit your limit · resets 7:50pm (America/New_York)",
    {},
    now,
  )
  assert.equal(filled['anthropic-ratelimit-unified-5h-status'], 'rejected')
  assert.equal(filled['anthropic-ratelimit-unified-5h-reset'], String(Date.parse('2026-09-23T23:50:00Z') / 1000))
  const weekly = extraHeadersFromLimitError("You've hit your weekly limit · resets Sep 25, 3pm (UTC)", {}, now)
  assert.equal(weekly['anthropic-ratelimit-unified-7d-status'], 'rejected')
  assert.equal(weekly['anthropic-ratelimit-unified-5h-status'], undefined)
  const kept = extraHeadersFromLimitError('hit your limit', {
    'anthropic-ratelimit-unified-5h-status': 'allowed_warning',
  })
  assert.equal(kept['anthropic-ratelimit-unified-5h-status'], 'allowed_warning')
})

test('limit error without a fresh reset does not inherit the elapsed reset', () => {
  const q = new AccountQuota({ dataDir: tmpDir(), config: {} })
  const elapsed = String(Math.floor((Date.now() - 3_600_000) / 1000))
  q.ingestHeaders('elapsed-5h', {
    'anthropic-ratelimit-unified-5h-status': 'allowed',
    'anthropic-ratelimit-unified-5h-utilization': '0.4',
    'anthropic-ratelimit-unified-5h-reset': elapsed,
  })
  q.ingestHeaders('elapsed-5h', extraHeadersFromLimitError('hit your limit', {}), null, {
    exhausted: true,
    countRequest: false,
  })
  const acc = q.repo.get('elapsed-5h')
  assert.equal(acc.unified.headers['5h'].status, 'rejected')
  assert.equal(acc.unified.headers['5h'].reset, null)
  assert.ok(acc.unified.headers.exhausted_at)
})

test('cli rate_limit_event copies unifiedWindows utilization', () => {
  const q = new AccountQuota({ dataDir: tmpDir(), config: {} })
  q.ingestCliRateLimit('a4-util', {
    rateLimitType: 'five_hour',
    status: 'allowed',
    resetsAt: 1893456000,
    unifiedWindows: { five_hour: { utilization: 81 } },
  })
  const acc = q.snapshot().accounts.find((a) => a.account_id === 'a4-util')
  assert.equal(acc.unified.headers['5h'].utilization, 0.81)
  assert.equal(acc.unified.headers['5h'].status, 'allowed')
})

test('tryAcquire enforces and releases the configured concurrency cap', () => {
  const q = new AccountQuota({
    dataDir: tmpDir(),
    accounts: [{ account_id: 'acc-reserve', max_concurrency: 1, concurrency_override: 1 }],
  })
  assert.equal(q.tryAcquire('acc-reserve').ok, true)
  assert.equal(q.tryAcquire('acc-reserve').reason, 'concurrency_limit')
  q.release('acc-reserve')
  assert.equal(q.tryAcquire('acc-reserve').ok, true)
  q.release('acc-reserve')
})

test('state persists across re-open (same dataDir)', () => {
  const dir = tmpDir()
  const q1 = new AccountQuota({ dataDir: dir, config: {} })
  q1.ingestHeaders('a5', { 'anthropic-ratelimit-unified-7d-utilization': '0.5' }, { input_tokens: 7, output_tokens: 3 })

  const q2 = new AccountQuota({ dataDir: dir, config: {} })
  const acc = q2.snapshot().accounts.find((a) => a.account_id === 'a5')
  assert.ok(acc)
  assert.equal(acc.unified['7d'].utilization, 0.5)
  assert.equal(acc.tokens_in, 7)
  assert.equal(acc.requests, 1)
  assert.equal(acc.recent_allocations.length, 1)
})

test('allocations trimmed to 50 per account', () => {
  const q = new AccountQuota({ dataDir: tmpDir(), config: {} })
  for (let i = 0; i < 60; i++) {
    q.ingestHeaders('a6', { 'anthropic-ratelimit-unified-5h-utilization': String(i / 100) })
  }
  assert.equal(q.repo.allocationCount('a6'), 50)
  const recent = q.repo.recentAllocations('a6', 5)
  assert.equal(recent.length, 5)
  assert.equal(recent[4].util_5h, 0.59)
})

test('max_concurrency 0 blocks instead of treating as unlimited', () => {
  const q = new AccountQuota({ dataDir: tmpDir(), config: { concurrency: { default_max_per_account: 20 } } })
  q.ensure({ account_id: 'zero', max_concurrency: 0 })
  q.setMaxConcurrency('zero', 0, { override: true })
  const gate = q.canAccept('zero')
  assert.equal(gate.ok, false)
  assert.equal(gate.reason, 'concurrency_limit')
  assert.equal(gate.detail.max, 0)
})

test('rebindToVm moves the UUID row onto the new slot', () => {
  const q = new AccountQuota({ dataDir: tmpDir(), config: {} })
  q.ensure({ account_id: '1c5a7a73', vm_id: 'vm-02', email: 'old@x' })
  q.rebindToVm('1c5a7a73', 'vm-04', { email: 'new@x' })
  const acc = q.snapshot().accounts.find((a) => a.account_id === '1c5a7a73')
  assert.equal(acc.vm_id, 'vm-04')
  assert.equal(acc.email, 'new@x')
})

test('concurrency inflight gate stays in memory', () => {
  const q = new AccountQuota({ dataDir: tmpDir(), config: { concurrency: { default_max_per_account: 1 } } })
  q.ensure({ account_id: 'a7' })
  q.setMaxConcurrency('a7', 1, { override: true })
  q.acquire('a7')
  const gate = q.canAccept('a7')
  assert.equal(gate.ok, false)
  assert.equal(gate.reason, 'concurrency_limit')
  q.release('a7')
  assert.equal(q.canAccept('a7').ok, true)
})

test('rpm window blocks then recovers', () => {
  const q = new AccountQuota({ dataDir: tmpDir(), config: {} })
  q.ensure({ account_id: 'rpm-acc', max_concurrency: 8 })
  q.setMaxRpm('rpm-acc', 2, { override: true })
  assert.equal(q.tryAcquire('rpm-acc').ok, true)
  q.release('rpm-acc')
  assert.equal(q.tryAcquire('rpm-acc').ok, true)
  q.release('rpm-acc')
  const gate = q.canAccept('rpm-acc')
  assert.equal(gate.ok, false)
  assert.equal(gate.reason, 'rpm_limit')
  assert.equal(gate.detail.max, 2)
  assert.ok(gate.detail.reset_at > Date.now())
})

test('max_rpm 0 is unlimited', () => {
  const q = new AccountQuota({ dataDir: tmpDir(), config: {} })
  q.ensure({ account_id: 'rpm-off', max_concurrency: 8, max_rpm: 0 })
  for (let i = 0; i < 5; i++) {
    assert.equal(q.tryAcquire('rpm-off').ok, true)
    q.release('rpm-off')
  }
  assert.equal(q.canAccept('rpm-off').ok, true)
})

test('quota gate still blocks before RPM wait', () => {
  const q = new AccountQuota({
    dataDir: tmpDir(),
    config: { quota: { safety_ratio: 0.85, block_on_5h: true, block_on_7d: true } },
  })
  q.ensure({ account_id: 'rpm-quota', max_concurrency: 8, max_rpm: 60 })
  q.ingestHeaders('rpm-quota', {
    'anthropic-ratelimit-unified-5h-utilization': '1',
    'anthropic-ratelimit-unified-5h-status': 'rejected',
    'anthropic-ratelimit-unified-5h-reset': new Date(Date.now() + 3600_000).toISOString(),
  })
  const gate = q.canAccept('rpm-quota')
  assert.equal(gate.ok, false)
  assert.equal(gate.reason, 'quota_5h_cli')
})

test('ingestOAuthUsage stores 5h/7d and isolated fable limit', () => {
  const q = new AccountQuota({
    dataDir: tmpDir(),
    config: { quota: { safety_ratio: 0.95, block_on_5h: true, block_on_7d: true } },
  })
  q.ingestOAuthUsage('acc-fable', {
    ok: true,
    five_hour: { utilization: 0.2, resets_at: '2026-08-18T20:00:00Z', status: 'allowed' },
    seven_day: { utilization: 0.4, resets_at: '2026-08-24T00:00:00Z', status: 'allowed' },
    seven_day_sonnet: { utilization: 0.1, resets_at: '2026-08-24T00:00:00Z', status: 'allowed' },
    extra_usage: { is_enabled: false, status: 'rejected' },
    fable: {
      ok: false,
      limited: true,
      banned: false,
      status: 429,
      model: 'claude-fable-5',
      reset_at: '2026-08-25T00:00:00Z',
    },
    seven_day_oi: { utilization: 0.54, resets_at: '2026-08-25T00:00:00Z', status: 'allowed' },
    probed_at: '2026-08-18T12:00:00Z',
  })
  const acc = q.repo.get('acc-fable')
  assert.equal(acc.unified['5h'].utilization, 0.2)
  assert.equal(acc.unified['7d'].utilization, 0.4)
  assert.equal(acc.unified.fable.limited, false)
  assert.equal(acc.unified.fable.utilization, 0.54)
  assert.equal(acc.unified['7d_oi'].utilization, 0.54)
  assert.equal(acc.unified['7d_oi'].status, 'allowed')
  assert.equal(acc.unified.seven_day_sonnet.utilization, 0.1)
  const gate = q.canAccept('acc-fable')
  assert.equal(gate.ok, true, 'fable weekly limit must not block the whole account')
})

test('official /usage 429 keeps the last successful probe', () => {
  const q = new AccountQuota({
    dataDir: tmpDir(),
    config: { quota: { safety_ratio: 0.95, block_on_5h: true, block_on_7d: true } },
  })
  q.ingestOAuthUsage('acc-rl', {
    ok: true,
    source: 'official-cc-usage',
    usage_status: 200,
    five_hour: { utilization: 0.37, status: 'allowed', resets_at: '2026-08-25T10:00:00Z' },
    seven_day: { utilization: 0.48, status: 'allowed' },
    probed_at: '2026-08-25T04:00:00.000Z',
  })
  q.ingestOAuthUsage('acc-rl', {
    ok: false,
    source: 'official-cc-usage',
    usage_status: 429,
    rate_limited: true,
    usage_error: 'Rate limited. Please try again later.',
    probed_at: '2026-08-25T05:35:00.000Z',
  })
  const acc = q.repo.get('acc-rl')
  const lp = acc.unified.last_probe
  assert.equal(lp.ok, true)
  assert.equal(lp.error, null)
  assert.equal(lp.rate_limited, true)
  assert.equal(acc.unified.official?.['5h']?.utilization ?? acc.unified['5h']?.utilization, 0.37)
  assert.ok(Date.parse(acc.unified.usage_rate_limited_until) > Date.now())
})

test('usage ok plus fable 401 does not poison last_probe with revoke text', () => {
  const q = new AccountQuota({
    dataDir: tmpDir(),
    config: { quota: { safety_ratio: 0.95, block_on_5h: true, block_on_7d: true } },
  })
  q.ingestOAuthUsage('acc-pro-401', {
    ok: true,
    usage_status: 200,
    five_hour: { utilization: 0, status: 'allowed' },
    seven_day: { utilization: 0, status: 'allowed' },
    fable: {
      ok: false,
      banned: true,
      plan_denied: false,
      status: 401,
      error: 'OAuth access token has been revoked.',
      model: 'claude-fable-5',
    },
    probed_at: '2026-08-22T08:42:00.000Z',
  })
  const acc = q.repo.get('acc-pro-401')
  assert.equal(acc.unified.last_probe.error, null)
  assert.equal(acc.unified.last_probe.ok, true)
  assert.equal(acc.unified.fable.banned, false)
  assert.equal(acc.unified.fable.plan_denied, false)
  q.clearGrantRevokeLeftover('acc-pro-401')
  const after = q.repo.get('acc-pro-401')
  assert.equal(after.unified.last_probe.error, null)
  assert.equal(after.unified.fable.plan_denied, false)
  assert.equal(after.unified.account_tier, undefined)
})

test('Fable 403 does not classify Pro when official usage cannot verify the grant', () => {
  const q = new AccountQuota({ dataDir: tmpDir(), config: {} })
  q.ingestOAuthUsage('acc-uncertain-403', {
    ok: false,
    usage_status: 500,
    fable: { ok: false, plan_denied: true, status: 403, model: 'claude-fable-5' },
    probed_at: new Date().toISOString(),
  })
  const acc = q.repo.get('acc-uncertain-403')
  assert.equal(acc.unified.account_tier, undefined)
  assert.equal(acc.unified.fable.plan_denied, false)
})

test('official usage without Fable evidence does not classify an unprobed account as Pro', () => {
  const q = new AccountQuota({ dataDir: tmpDir(), config: {} })
  q.ingestOAuthUsage('acc-unprobed', {
    ok: true,
    usage_status: 200,
    usage_has_fable: false,
    five_hour: { utilization: 0.1, status: 'allowed' },
    probed_at: new Date().toISOString(),
  })
  const acc = q.repo.get('acc-unprobed')
  assert.equal(acc.unified.account_tier, undefined)
  assert.equal(acc.unified.fable, undefined)
})

test('complete official usage without Fable classifies Pro', () => {
  const q = new AccountQuota({ dataDir: tmpDir(), config: {} })
  q.ingestOAuthUsage('acc-complete-pro', {
    ok: true,
    usage_status: 200,
    limits_present: true,
    usage_has_fable: false,
    five_hour: { utilization: 0.1, status: 'allowed' },
    seven_day: { utilization: 0.2, status: 'allowed' },
    probed_at: new Date().toISOString(),
  })
  const acc = q.repo.get('acc-complete-pro')
  assert.equal(acc.unified.usage_has_fable, false)
  assert.equal(acc.unified.account_tier, 'pro')
})

test('complete official usage overrides a stale profile tier', () => {
  const q = new AccountQuota({ dataDir: tmpDir(), config: {} })
  q.ensure({ account_id: 'acc-stale-profile' })
  q.setAccountTier('acc-stale-profile', 'max', { source: 'profile' })
  q.ingestOAuthUsage('acc-stale-profile', {
    ok: true,
    usage_status: 200,
    limits_present: true,
    usage_has_fable: false,
    five_hour: { utilization: 0.1, status: 'allowed' },
    seven_day: { utilization: 0.2, status: 'allowed' },
    probed_at: new Date().toISOString(),
  })
  const acc = q.repo.get('acc-stale-profile')
  assert.equal(acc.unified.account_tier, 'pro')
  assert.equal(acc.unified.account_tier_source, 'usage')
})

test('setup-token usage scope failure preserves historical tier and does not mark grant dead', () => {
  const q = new AccountQuota({ dataDir: tmpDir(), config: {} })
  q.ensure({ account_id: 'acc-setup-scope' })
  q.setAccountTier('acc-setup-scope', 'max', { source: 'usage' })
  q.ingestOAuthUsage('acc-setup-scope', {
    ok: false,
    usage_status: 403,
    usage_scope_missing: true,
    usage_error: '当前凭证缺少 user:profile scope，需导入完整 OAuth 后才能探测官方 /usage',
    probed_at: new Date().toISOString(),
  })
  const acc = q.repo.get('acc-setup-scope')
  assert.equal(acc.unified.account_tier, 'max')
  assert.equal(acc.unified.fable, undefined)
  assert.equal(acc.unified.last_probe.ok, false)
  assert.match(acc.unified.last_probe.error, /user:profile/)
})

test('incomplete official usage without Fable does not downgrade a stored Max', () => {
  const q = new AccountQuota({ dataDir: tmpDir(), config: {} })
  q.ensure({ account_id: 'acc-incomplete-max' })
  q.setAccountTier('acc-incomplete-max', 'max', { source: 'usage' })
  q.ingestOAuthUsage('acc-incomplete-max', {
    ok: true,
    usage_status: 200,
    usage_has_fable: false,
    five_hour: { utilization: 0.1, status: 'allowed' },
    probed_at: new Date().toISOString(),
  })
  const acc = q.repo.get('acc-incomplete-max')
  assert.equal(acc.unified.usage_has_fable, undefined)
  assert.equal(acc.unified.account_tier, 'max')
})

test('clearGrantRevokeLeftover drops stale revoke after refresh', () => {
  const q = new AccountQuota({
    dataDir: tmpDir(),
    config: { quota: { safety_ratio: 0.95, block_on_5h: true, block_on_7d: true } },
  })
  q.ingestOAuthUsage('acc-stale', {
    ok: false,
    usage_status: 401,
    fable: { ok: false, banned: true, status: 401, error: 'OAuth access token has been revoked.' },
    usage_error: 'OAuth access token has been revoked.',
    probed_at: '2026-08-22T08:42:00.000Z',
  })
  assert.match(String(q.repo.get('acc-stale').unified.last_probe.error || ''), /revoked/i)
  q.clearGrantRevokeLeftover('acc-stale')
  const acc = q.repo.get('acc-stale')
  assert.equal(acc.unified.last_probe.error, null)
  assert.equal(acc.unified.fable.banned, false)
  assert.equal(acc.unified.fable.plan_denied, false)
  assert.equal(acc.unified.account_tier, undefined)
})

test('clearGrantRevokeLeftover keeps stored Max off leftover Fable revoke', () => {
  const q = new AccountQuota({
    dataDir: tmpDir(),
    config: { quota: { safety_ratio: 0.95, block_on_5h: true, block_on_7d: true } },
  })
  q.ingestOAuthUsage('acc-max', {
    ok: true,
    usage_status: 200,
    limits_present: true,
    usage_has_fable: true,
    five_hour: { utilization: 0, status: 'allowed' },
    seven_day: { utilization: 0, status: 'allowed' },
    fable: { ok: true, status: 200, model: 'claude-fable-5' },
    seven_day_oi: { utilization: 0.1, resets_at: '2026-09-01T00:00:00Z', status: 'allowed' },
    probed_at: '2026-08-22T08:42:00.000Z',
  })
  assert.equal(q.repo.get('acc-max').unified.account_tier, 'max')
  q.ingestOAuthUsage('acc-max', {
    ok: false,
    usage_status: 401,
    fable: { ok: false, banned: true, status: 401, error: 'OAuth access token has been revoked.' },
    usage_error: 'OAuth access token has been revoked.',
    probed_at: '2026-08-27T08:00:00.000Z',
  })
  q.clearGrantRevokeLeftover('acc-max')
  const acc = q.repo.get('acc-max')
  assert.equal(acc.unified.account_tier, 'max')
  assert.equal(acc.unified.fable.banned, false)
  assert.equal(acc.unified.fable.plan_denied, false)
})

test('fable 429 without 7d_oi window does not invent a full Fable quota', () => {
  const q = new AccountQuota({
    dataDir: tmpDir(),
    config: { quota: { safety_ratio: 0.95, block_on_5h: true, block_on_7d: true } },
  })
  q.ingestOAuthUsage('acc-pro', {
    ok: true,
    five_hour: { utilization: 0.1, status: 'allowed' },
    seven_day: { utilization: 0.2, status: 'allowed' },
    fable: { ok: false, limited: true, banned: false, plan_denied: false, status: 429, model: 'claude-fable-5' },
    probed_at: '2026-08-22T00:00:00Z',
  })
  const acc = q.repo.get('acc-pro')
  assert.equal(acc.unified.fable.limited, false)
  assert.equal(acc.unified.fable.plan_denied, false)
  assert.equal(acc.unified.account_tier, undefined)
  assert.equal(acc.unified['7d_oi']?.status || null, null)
  assert.equal(q.canAccept('acc-pro').ok, true)
  assert.equal(q.fableWindowLimited('acc-pro'), false)
})

test('official usage without Fable hop does not turn leftover 429 into Pro', () => {
  const q = new AccountQuota({
    dataDir: tmpDir(),
    config: { quota: { safety_ratio: 0.95, block_on_5h: true, block_on_7d: true } },
  })
  q.ingestOAuthUsage('acc-pro-skip', {
    ok: true,
    five_hour: { utilization: 0.1, status: 'allowed' },
    seven_day: { utilization: 0.2, status: 'allowed' },
    fable: {
      ok: false,
      limited: true,
      banned: false,
      plan_denied: false,
      status: 429,
      error: 'Error',
      model: 'claude-fable-5',
    },
    probed_at: '2026-08-22T00:00:00Z',
  })
  assert.equal(q.repo.get('acc-pro-skip').unified.account_tier, undefined)
  q.ingestOAuthUsage('acc-pro-skip', {
    ok: true,
    usage_status: 200,
    source: 'official-cc-usage',
    five_hour: { utilization: 0.03, status: 'allowed' },
    seven_day: { utilization: 0.11, status: 'allowed' },
    probed_at: '2026-08-24T00:00:00Z',
  })
  const acc = q.repo.get('acc-pro-skip')
  assert.equal(acc.unified.fable.plan_denied, false)
  assert.equal(acc.unified.fable.ok, false)
  assert.equal(acc.unified.fable.error, 'Error')
  assert.equal(acc.unified.account_tier, undefined)
})

test('Fable hop alone does not classify Pro; complete usage can flip stored Pro to Max', () => {
  const q = new AccountQuota({
    dataDir: tmpDir(),
    config: { quota: { safety_ratio: 0.95, block_on_5h: true, block_on_7d: true } },
  })
  q.ingestOAuthUsage('acc-mispro', {
    ok: true,
    usage_status: 200,
    five_hour: { utilization: 0.1, status: 'allowed' },
    seven_day: { utilization: 0.2, status: 'allowed' },
    fable: { ok: false, plan_denied: true, status: 403, model: 'claude-fable-5' },
    probed_at: '2026-08-22T00:00:00Z',
  })
  assert.equal(q.repo.get('acc-mispro').unified.account_tier, undefined)
  q.setAccountTier('acc-mispro', 'pro', { source: 'usage' })
  q.ingestOAuthUsage('acc-mispro', {
    ok: true,
    usage_status: 200,
    limits_present: true,
    usage_has_fable: true,
    five_hour: { utilization: 0.1, status: 'allowed' },
    seven_day: { utilization: 0.2, resets_at: '2026-08-24T00:00:00Z', status: 'allowed' },
    seven_day_oi: { utilization: 0.21, resets_at: '2026-08-24T00:00:00Z', status: 'allowed' },
    fable: { ok: false, plan_denied: true, status: 403, model: 'claude-fable-5' },
    probed_at: '2026-08-24T00:00:00Z',
  })
  const acc = q.repo.get('acc-mispro')
  assert.equal(acc.unified.account_tier, 'max')
  assert.equal(acc.unified.usage_has_fable, true)
  assert.equal(acc.unified.fable.plan_denied, false)
  assert.equal(acc.unified.fable.ok, true)
})

test('7d_oi window is Fable-only and does not block the account', () => {
  const q = new AccountQuota({
    dataDir: tmpDir(),
    config: { quota: { safety_ratio: 0.95, block_on_5h: true, block_on_7d: true } },
  })
  const reset = futureReset(7 * 24 * 3600_000)
  q.ingestHeaders('acc-oi', {
    'anthropic-ratelimit-unified-7d_oi-utilization': '1',
    'anthropic-ratelimit-unified-7d_oi-status': 'rejected',
    'anthropic-ratelimit-unified-7d_oi-reset': reset,
    'anthropic-ratelimit-unified-representative-claim': 'seven_day_overage_included',
  })
  assert.equal(q.canAccept('acc-oi').ok, true)
  assert.equal(q.fableWindowLimited('acc-oi'), true)
  assert.equal(q.fableWindowResetAt('acc-oi'), Date.parse(reset))
})

test('7d_oi rejected with elapsed second-level reset is not Fable-limited', () => {
  const q = new AccountQuota({
    dataDir: tmpDir(),
    config: { quota: { safety_ratio: 0.95, block_on_5h: true, block_on_7d: true } },
  })
  const now = Date.parse('2026-10-19T09:00:00Z')
  const resetSec = '1792206000'
  const acc = q.ensure({ account_id: 'acc-oi-elapsed' })
  acc.unified['7d_oi'] = {
    utilization: 1,
    reset: resetSec,
    status: 'rejected',
    claim: 'seven_day_overage_included',
  }
  q.repo.save(acc)
  assert.ok(parseResetMs(resetSec) <= now)
  assert.equal(q.fableWindowLimited('acc-oi-elapsed', now), false)
  assert.equal(q.fableWindowResetAt('acc-oi-elapsed'), parseResetMs(resetSec))
})

test('7d_oi rejected without reset stays Fable-limited', () => {
  const q = new AccountQuota({ dataDir: tmpDir(), config: {} })
  const acc = q.ensure({ account_id: 'acc-oi-no-reset' })
  acc.unified['7d_oi'] = { utilization: 1, status: 'rejected' }
  q.repo.save(acc)
  assert.equal(q.fableWindowLimited('acc-oi-no-reset'), true)
  assert.equal(q.fableWindowResetAt('acc-oi-no-reset'), null)
})

test('7d_oi rejected with future second-level reset stays Fable-limited', () => {
  const q = new AccountQuota({ dataDir: tmpDir(), config: {} })
  const now = Date.parse('2026-10-19T09:00:00Z')
  const resetSec = '1792810800'
  const acc = q.ensure({ account_id: 'acc-oi-future' })
  acc.unified['7d_oi'] = { utilization: 1, reset: resetSec, status: 'rejected' }
  q.repo.save(acc)
  assert.ok(parseResetMs(resetSec) > now)
  assert.equal(q.fableWindowLimited('acc-oi-future', now), true)
  assert.equal(q.fableWindowResetAt('acc-oi-future'), parseResetMs(resetSec))
})

test('persistEffectiveWindows clears elapsed unified 7d_oi', () => {
  const q = new AccountQuota({ dataDir: tmpDir(), config: {} })
  const now = Date.parse('2026-10-19T09:00:00Z')
  const acc = q.ensure({ account_id: 'acc-wipe-oi' })
  acc.unified['7d_oi'] = { utilization: 1, reset: '1792206000', status: 'rejected' }
  acc.unified.headers = { '5h': { utilization: 0.1, status: 'allowed', reset: '2099-01-01T00:00:00Z' } }
  q.repo.save(acc)
  q.persistEffectiveWindows('acc-wipe-oi', { now })
  const oi = q.repo.get('acc-wipe-oi').unified['7d_oi']
  assert.equal(oi.utilization, 0)
  assert.equal(oi.status, 'active')
  assert.equal(oi.stale_reason, 'reset_elapsed')
})

test('probe 5h rejected with no last_used stays a hard block until reset', () => {
  const q = new AccountQuota({
    dataDir: tmpDir(),
    config: { quota: { safety_ratio: 0.95, block_on_5h: true, block_on_7d: true } },
  })
  const reset = new Date(Date.now() + 4 * 3600_000).toISOString()
  q.ingestOAuthUsage('acc-sticky', {
    ok: true,
    five_hour: { utilization: 1, resets_at: reset, status: 'rejected' },
    seven_day: { utilization: 0, status: 'allowed' },
    probed_at: new Date().toISOString(),
  })
  assert.equal(q.canAccept('acc-sticky').ok, false)
  const acc = q.snapshot().accounts.find((a) => a.account_id === 'acc-sticky')
  assert.equal(Number(acc.unified['5h'].utilization), 1)
  assert.equal(acc.unified['5h'].status, 'rejected')
})

test('official probe fills Extra reset when Extra has usage but no reset', () => {
  const q = new AccountQuota({ dataDir: tmpDir(), config: {} })
  q.ingestHeaders('acc-no-reset', {
    'anthropic-ratelimit-unified-5h-utilization': '0.44',
    'anthropic-ratelimit-unified-5h-status': 'allowed',
  })
  assert.equal(q.repo.get('acc-no-reset').unified.headers['5h'].reset, null)
  const reset = futureReset(4 * 3600_000)
  q.ingestOAuthUsage('acc-no-reset', {
    ok: true,
    source: 'official-cc-usage',
    five_hour: { utilization: 0.12, status: 'allowed', resets_at: reset },
    seven_day: { utilization: 0.08, status: 'allowed', resets_at: futureReset(6 * 24 * 3600_000) },
    probed_at: new Date().toISOString(),
  })
  const acc = q.repo.get('acc-no-reset')
  assert.equal(acc.unified.headers['5h'].utilization, 0.44)
  assert.equal(acc.unified.headers['5h'].reset, reset)
})

test('official leftover 100% does not overwrite live Extra allowed', () => {
  const q = new AccountQuota({
    dataDir: tmpDir(),
    config: { quota: { safety_ratio: 0.95, block_on_5h: true, block_on_7d: true } },
  })
  q.ingestHeaders('acc-live', {
    'anthropic-ratelimit-unified-5h-utilization': '0.36',
    'anthropic-ratelimit-unified-5h-status': 'allowed',
    'anthropic-ratelimit-unified-5h-reset': futureReset(4 * 3600_000),
  })
  q.ingestOAuthUsage('acc-live', {
    ok: true,
    source: 'official-cc-usage',
    five_hour: { utilization: 1, resets_at: new Date(Date.now() + 3600_000).toISOString(), status: 'rejected' },
    seven_day: { utilization: 0.3, status: 'allowed' },
    probed_at: new Date().toISOString(),
  })
  const acc = q.repo.get('acc-live')
  assert.equal(acc.unified.official['5h'].utilization, 1)
  assert.equal(acc.unified.headers['5h'].utilization, 0.36)
  assert.equal(acc.unified.headers['5h'].status, 'allowed')
  assert.equal(q.canAccept('acc-live').ok, true)
})

test('successful probe overwrites leftover rejected when official percent is low', () => {
  const q = new AccountQuota({ dataDir: tmpDir(), config: {} })
  q.ingestHeaders(
    'acc-stale-status',
    {
      'anthropic-ratelimit-unified-5h-utilization': '1',
      'anthropic-ratelimit-unified-5h-status': 'rejected',
    },
    null,
    { exhausted: true, status: 429 },
  )
  q.ingestOAuthUsage('acc-stale-status', {
    ok: true,
    source: 'official-cc-usage',
    five_hour: { utilization: 0.12, resets_at: new Date(Date.now() + 3600_000).toISOString(), status: 'allowed' },
    seven_day: { utilization: 0.2, status: 'allowed' },
    probed_at: new Date().toISOString(),
  })
  const acc = q.repo.get('acc-stale-status')
  assert.equal(acc.unified['5h'].utilization, 0.12)
  assert.equal(acc.unified['5h'].status, 'allowed')
  assert.equal(q.canAccept('acc-stale-status').ok, true)
})

test('probe 5h rejected stays blocked when last_used is missing', () => {
  const q = new AccountQuota({
    dataDir: tmpDir(),
    config: { quota: { safety_ratio: 0.95, block_on_5h: true, block_on_7d: true } },
  })
  q.ingestOAuthUsage('acc-no-used', {
    ok: true,
    source: 'official-cc-usage',
    five_hour: {
      utilization: 1,
      resets_at: new Date(Date.now() + 4 * 3600_000).toISOString(),
      status: 'rejected',
    },
    seven_day: { utilization: 0, status: 'allowed' },
    probed_at: new Date().toISOString(),
  })
  const gate = q.canAccept('acc-no-used')
  assert.equal(gate.ok, false)
  assert.equal(gate.reason, 'quota_5h_cli')
})

test('probe 5h rejected stays blocked when the slot was used in this window', () => {
  const q = new AccountQuota({
    dataDir: tmpDir(),
    config: { quota: { safety_ratio: 0.95, block_on_5h: true, block_on_7d: true } },
  })
  const reset = new Date(Date.now() + 4 * 3600_000).toISOString()
  q.attachRuntimeRepo({
    get: () => ({ last_used_at: Date.now() - 60_000 }),
  })
  q.ingestOAuthUsage('acc-hot', {
    ok: true,
    five_hour: { utilization: 1, resets_at: reset, status: 'rejected' },
    seven_day: { utilization: 0, status: 'allowed' },
    probed_at: new Date().toISOString(),
  })
  const gate = q.canAccept('acc-hot')
  assert.equal(gate.ok, false)
  assert.equal(gate.reason, 'quota_5h_cli')
})

test('persistEffectiveWindows writes a cleared 5h after reset elapsed', () => {
  const q = new AccountQuota({ dataDir: tmpDir(), config: {} })
  q.ingestOAuthUsage('acc-persist', {
    ok: true,
    source: 'vm-oauth-usage',
    five_hour: {
      utilization: 1,
      status: 'rejected',
      resets_at: new Date(Date.now() - 30_000).toISOString(),
    },
    seven_day: { utilization: 0.2, status: 'allowed' },
    probed_at: new Date(Date.now() - 3600_000).toISOString(),
  })
  const saved = q.persistEffectiveWindows('acc-persist')
  assert.equal(Number(saved.unified['5h'].utilization), 0)
  assert.equal(saved.unified['5h'].status, 'active')
  assert.equal(saved.unified['5h'].stale, true)
  assert.equal(q.canAccept('acc-persist').ok, true)
})

test('elapsed 5h reset is not a hard block even after a live header write', () => {
  const q = new AccountQuota({
    dataDir: tmpDir(),
    config: { quota: { safety_ratio: 0.95, block_on_5h: true, block_on_7d: true } },
  })
  q.ingestHeaders('acc-elapsed', {
    'anthropic-ratelimit-unified-5h-utilization': '1',
    'anthropic-ratelimit-unified-5h-status': 'rejected',
    'anthropic-ratelimit-unified-5h-reset': new Date(Date.now() - 60_000).toISOString(),
  })
  assert.equal(q.canAccept('acc-elapsed').ok, true)
})

test('429 unified exhausted marks headers rejected without inventing official 100%', () => {
  const q = new AccountQuota({ dataDir: tmpDir(), config: {} })
  q.ingestHeaders(
    'acc-429',
    {
      'anthropic-ratelimit-unified-5h-utilization': '0.84',
      'anthropic-ratelimit-unified-5h-status': 'rejected',
    },
    null,
    { exhausted: true, status: 429 },
  )
  const acc = q.repo.get('acc-429')
  assert.equal(acc.unified.headers['5h'].status, 'rejected')
  assert.equal(acc.unified.headers['5h'].utilization, 0.84)
  assert.notEqual(acc.unified.official?.['5h']?.utilization, 1)
  assert.equal(q.canAccept('acc-429').ok, false)
})

test('exhausted 429 with only a seven_day claim rejects 7d, not 5h', () => {
  const q = new AccountQuota({ dataDir: tmpDir(), config: {} })
  q.ingestHeaders('acc-claim7', {
    'anthropic-ratelimit-unified-5h-utilization': '0.1',
    'anthropic-ratelimit-unified-5h-status': 'allowed',
  })
  q.ingestHeaders('acc-claim7', { 'anthropic-ratelimit-unified-representative-claim': 'seven_day' }, null, {
    exhausted: true,
    status: 429,
    countRequest: false,
  })
  const acc = q.repo.get('acc-claim7')
  assert.equal(acc.unified.headers['7d'].status, 'rejected')
  assert.equal(acc.unified.headers['5h'].status, 'allowed')
})

test('local 429 without quota evidence does not reject the 5h window', () => {
  const q = new AccountQuota({ dataDir: tmpDir(), config: {} })
  q.ingestHeaders('acc-local-429', {
    'anthropic-ratelimit-unified-5h-utilization': '0.23',
    'anthropic-ratelimit-unified-5h-status': 'allowed',
    'anthropic-ratelimit-unified-7d-utilization': '0.04',
    'anthropic-ratelimit-unified-7d-status': 'allowed',
  })
  q.ingestHeaders('acc-local-429', {}, null, { status: 429, exhausted: false, countRequest: false })
  q.ingestHeaders('acc-local-503', {
    'anthropic-ratelimit-unified-5h-utilization': '0.23',
    'anthropic-ratelimit-unified-5h-status': 'allowed',
  })
  q.ingestHeaders('acc-local-503', {}, null, { status: 503, exhausted: false, countRequest: false })
  const local = q.repo.get('acc-local-429')
  assert.equal(local.unified.headers['5h'].status, 'allowed')
  assert.equal(local.unified.headers['5h'].utilization, 0.23)
  assert.equal(local.unified.headers['7d'].status, 'allowed')
  assert.equal(q.repo.get('acc-local-503').unified.headers['5h'].status, 'allowed')
  q.ingestHeaders(
    'acc-header-429',
    {
      'anthropic-ratelimit-unified-5h-utilization': '0.9',
      'anthropic-ratelimit-unified-5h-status': 'rejected',
    },
    null,
    { status: 429, exhausted: false, countRequest: false },
  )
  assert.equal(q.repo.get('acc-header-429').unified.headers['5h'].status, 'rejected')
  assert.equal(q.canAccept('acc-local-429').ok, true)
  assert.equal(q.canAccept('acc-header-429').ok, false)
})

test('stuck 5h header with growing tokens does not lift official utilization', () => {
  const q = new AccountQuota({
    dataDir: tmpDir(),
    config: { quota: { block_on_5h: true }, tiers: { default: { limit_5h: 0.85 } } },
  })
  q.ingestOAuthUsage('acc-stall', {
    ok: true,
    source: 'official-cc-usage',
    five_hour: { utilization: 0.44, status: 'allowed', resets_at: futureReset(4 * 3600_000) },
    seven_day: { utilization: 0.36, status: 'allowed' },
    probed_at: new Date().toISOString(),
  })
  q.ingestHeaders(
    'acc-stall',
    { 'anthropic-ratelimit-unified-5h-utilization': '0.44' },
    { input_tokens: 100, output_tokens: 20 },
  )
  q.ingestHeaders(
    'acc-stall',
    { 'anthropic-ratelimit-unified-5h-utilization': '0.44' },
    { input_tokens: 8000, output_tokens: 2000 },
  )
  const acc = q.repo.get('acc-stall')
  assert.equal(acc.unified.official['5h'].utilization, 0.44)
  assert.equal(acc.unified['5h'].utilization, 0.44)
  assert.equal(acc.unified.header_stall, 0)
  assert.equal(q.canAccept('acc-stall').ok, true)
})

test('official /usage 40 percent is 0.40 and stays under the 80 percent gate', () => {
  const q = new AccountQuota({
    dataDir: tmpDir(),
    config: { quota: { safety_ratio: 0.85, weekly_safety_ratio: 0.8, block_on_5h: true, block_on_7d: true } },
  })
  q.ingestOAuthUsage('acc-40', {
    ok: true,
    source: 'official-cc-usage',
    interpretations: {
      official: {
        five_hour: { utilization: 0.4, used_pct: 40, status: 'allowed' },
        seven_day: { utilization: 0.36, used_pct: 36, status: 'allowed' },
      },
    },
    probed_at: new Date().toISOString(),
  })
  const acc = q.repo.get('acc-40')
  assert.equal(acc.unified.official['5h'].utilization, 0.4)
  assert.equal(q.canAccept('acc-40').ok, true)
})

test('persistEffectiveWindows clears leftover quota cooldown when official is under the gate', () => {
  const q = new AccountQuota({
    dataDir: tmpDir(),
    config: { quota: { safety_ratio: 0.85, block_on_5h: true, block_on_7d: true } },
  })
  const runtime = new Map()
  q.attachRuntimeRepo({
    get: (id) => runtime.get(id) || null,
    upsert: (row) => {
      runtime.set(row.account_id, { ...runtime.get(row.account_id), ...row })
    },
    updateWindow: () => {},
  })
  runtime.set('acc-reconcile', {
    account_id: 'acc-reconcile',
    vm_id: 'vm-13',
    cooldown_until: Date.now() + 3600_000,
    cooldown_reason: 'account_quota_exhausted',
  })
  q.ingestOAuthUsage('acc-reconcile', {
    ok: true,
    source: 'official-cc-usage',
    five_hour: { utilization: 0.44, status: 'allowed', resets_at: futureReset(4 * 3600_000) },
    seven_day: { utilization: 0.36, status: 'allowed' },
    probed_at: new Date().toISOString(),
  })
  assert.equal(runtime.get('acc-reconcile').cooldown_until, null)
  runtime.set('acc-reconcile', {
    ...runtime.get('acc-reconcile'),
    cooldown_until: Date.now() + 3600_000,
    cooldown_reason: 'account_quota_exhausted',
  })
  q.persistEffectiveWindows('acc-reconcile')
  assert.equal(runtime.get('acc-reconcile').cooldown_until, null)
  assert.equal(q.canAccept('acc-reconcile').ok, true)
})

test('official 0.44 allowed overwrites local 0.9 and clears quota cooldown', () => {
  const q = new AccountQuota({
    dataDir: tmpDir(),
    config: { quota: { safety_ratio: 0.85, block_on_5h: true, block_on_7d: true } },
  })
  const runtime = new Map()
  q.attachRuntimeRepo({
    get: (id) => runtime.get(id) || null,
    upsert: (row) => {
      runtime.set(row.account_id, { ...runtime.get(row.account_id), ...row })
    },
    updateWindow: () => {},
  })
  runtime.set('acc-clear', {
    account_id: 'acc-clear',
    vm_id: 'vm-13',
    cooldown_until: Date.now() + 3600_000,
    cooldown_reason: 'account_quota_exhausted',
  })
  q.ingestOAuthUsage('acc-clear', {
    ok: true,
    source: 'official-cc-usage',
    // 0.85 line + 0.05 default overshoot.
    five_hour: { utilization: 0.9, status: 'allowed', resets_at: futureReset(4 * 3600_000) },
    seven_day: { utilization: 0.36, status: 'allowed' },
    probed_at: new Date().toISOString(),
  })
  assert.equal(q.canAccept('acc-clear').ok, false)
  q.ingestOAuthUsage('acc-clear', {
    ok: true,
    source: 'official-cc-usage',
    five_hour: { utilization: 0.44, status: 'allowed', resets_at: futureReset(4 * 3600_000) },
    seven_day: { utilization: 0.36, status: 'allowed' },
    probed_at: new Date().toISOString(),
  })
  const acc = q.repo.get('acc-clear')
  assert.equal(acc.unified.official['5h'].utilization, 0.44)
  assert.equal(q.canAccept('acc-clear').ok, true)
  assert.equal(runtime.get('acc-clear').cooldown_until, null)
  assert.equal(runtime.get('acc-clear').cooldown_reason, null)
})

test('/usage 40 writes Extra 0.40; 1 percent writes 0.01 not 1.0', () => {
  const q = new AccountQuota({ dataDir: tmpDir(), config: { quota: { safety_ratio: 0.85, block_on_5h: true } } })
  q.ingestOAuthUsage('acc-scale', {
    ok: true,
    source: 'official-cc-usage',
    interpretations: {
      official: {
        five_hour: { utilization: 0.4, used_pct: 40, status: 'allowed' },
        seven_day: { utilization: 0.01, used_pct: 1, status: 'allowed' },
      },
    },
    probed_at: new Date().toISOString(),
  })
  const acc = q.repo.get('acc-scale')
  assert.equal(acc.unified.headers['5h'].utilization, 0.4)
  assert.equal(acc.unified.headers['7d'].utilization, 0.01)
  assert.notEqual(acc.unified.headers['7d'].utilization, 1)
})

test('official 0.90 plus header 0.40 is schedulable', () => {
  const q = new AccountQuota({
    dataDir: tmpDir(),
    config: { quota: { safety_ratio: 0.85, weekly_safety_ratio: 0.8, block_on_5h: true, block_on_7d: true } },
  })
  const acc = q.ensure({ account_id: 'acc-mix-open' })
  acc.unified.official = {
    '5h': { utilization: 0.9, status: 'allowed', reset: futureReset(4 * 3600_000) },
    '7d': { utilization: 0.9, status: 'allowed' },
  }
  acc.unified['5h'] = acc.unified.official['5h']
  acc.unified['7d'] = acc.unified.official['7d']
  acc.unified.headers = {
    sampled_at: new Date().toISOString(),
    '5h': { utilization: 0.4, status: 'allowed', reset: futureReset(4 * 3600_000) },
    '7d': { utilization: 0.2, status: 'allowed' },
  }
  q.repo.save(acc)
  assert.equal(q.canAccept('acc-mix-open').ok, true)
})

test('header 0.90 plus official 0.40 hits the 5h gate', () => {
  const q = new AccountQuota({
    dataDir: tmpDir(),
    config: { quota: { safety_ratio: 0.85, weekly_safety_ratio: 0.8, block_on_5h: true, block_on_7d: true } },
  })
  const acc = q.ensure({ account_id: 'acc-mix-shut' })
  acc.unified.official = {
    '5h': { utilization: 0.4, status: 'allowed', reset: futureReset(4 * 3600_000) },
  }
  acc.unified.headers = {
    sampled_at: new Date().toISOString(),
    '5h': { utilization: 0.9, status: 'allowed', reset: futureReset(4 * 3600_000) },
  }
  q.repo.save(acc)
  const gate = q.canAccept('acc-mix-shut')
  assert.equal(gate.ok, false)
  assert.equal(gate.reason, 'quota_5h_safety')
})

test('elapsed Extra is not restored from leftover official 100%', () => {
  const q = new AccountQuota({ dataDir: tmpDir(), config: { quota: { safety_ratio: 0.85, block_on_5h: true } } })
  const nextReset = new Date(Date.now() + 4 * 3600_000).toISOString()
  q.ingestOAuthUsage('acc-restore', {
    ok: true,
    source: 'official-cc-usage',
    five_hour: { utilization: 1, status: 'rejected', resets_at: nextReset },
    seven_day: { utilization: 0.2, status: 'allowed', resets_at: nextReset },
    probed_at: new Date().toISOString(),
  })
  const acc = q.repo.get('acc-restore')
  acc.unified.headers['5h'] = {
    utilization: 1,
    status: 'rejected',
    reset: new Date(Date.now() - 30_000).toISOString(),
  }
  q.repo.save(acc)
  const saved = q.persistEffectiveWindows('acc-restore')
  assert.equal(Number(saved.unified.headers['5h'].utilization), 0)
  assert.equal(saved.unified.headers['5h'].status, 'active')
  assert.equal(q.canAccept('acc-restore').ok, true)
})

test('already-wiped Extra stays empty when official leftover is still 100%', () => {
  const q = new AccountQuota({ dataDir: tmpDir(), config: { quota: { safety_ratio: 0.85, block_on_5h: true } } })
  const nextReset = new Date(Date.now() + 4 * 3600_000).toISOString()
  q.ingestOAuthUsage('acc-stale-wipe', {
    ok: true,
    source: 'official-cc-usage',
    five_hour: { utilization: 1, status: 'rejected', resets_at: nextReset },
    seven_day: { utilization: 0.2, status: 'allowed', resets_at: nextReset },
    probed_at: new Date().toISOString(),
  })
  const acc = q.repo.get('acc-stale-wipe')
  acc.unified.headers['5h'] = {
    utilization: 0,
    status: 'active',
    reset: new Date(Date.now() - 30_000).toISOString(),
    stale: true,
    stale_reason: 'reset_elapsed',
  }
  q.repo.save(acc)
  const saved = q.persistEffectiveWindows('acc-stale-wipe')
  assert.equal(Number(saved.unified.headers['5h'].utilization), 0)
  assert.equal(saved.unified.headers['5h'].status, 'active')
  assert.equal(q.canAccept('acc-stale-wipe').ok, true)
})

test('persistEffectiveWindows heals Extra overwritten by leftover official 100%', () => {
  const q = new AccountQuota({ dataDir: tmpDir(), config: { quota: { safety_ratio: 0.85, block_on_5h: true } } })
  const reset = futureReset(4 * 3600_000)
  q.ingestHeaders('acc-heal', {
    'anthropic-ratelimit-unified-5h-utilization': '0.36',
    'anthropic-ratelimit-unified-5h-status': 'allowed',
    'anthropic-ratelimit-unified-5h-reset': reset,
  })
  const acc = q.repo.get('acc-heal')
  acc.unified.official = {
    '5h': { utilization: 1, status: 'rejected', reset },
    '7d': { utilization: 0.5, status: 'allowed' },
  }
  acc.unified['5h'] = acc.unified.official['5h']
  acc.unified.headers['5h'] = { utilization: 1, status: 'rejected', reset }
  acc.unified.headers.sampled_at = '2026-08-25T08:40:57.012Z'
  acc.last_probe = { ok: true, source: 'official-cc-usage', at: '2026-08-25T08:40:57.012Z' }
  acc.unified.last_probe = acc.last_probe
  q.repo.save(acc)
  const saved = q.persistEffectiveWindows('acc-heal')
  assert.equal(Number(saved.unified.headers['5h'].utilization), 0.36)
  assert.equal(saved.unified.headers['5h'].status, 'allowed')
  assert.equal(q.canAccept('acc-heal').ok, true)
})

test('elapsed header reset wipes Extra and becomes schedulable', () => {
  const q = new AccountQuota({ dataDir: tmpDir(), config: { quota: { safety_ratio: 0.85, block_on_5h: true } } })
  q.ingestHeaders('acc-wipe', {
    'anthropic-ratelimit-unified-5h-utilization': '0.91',
    'anthropic-ratelimit-unified-5h-status': 'rejected',
    'anthropic-ratelimit-unified-5h-reset': new Date(Date.now() - 30_000).toISOString(),
  })
  assert.equal(q.canAccept('acc-wipe').ok, true)
  const saved = q.persistEffectiveWindows('acc-wipe')
  assert.equal(Number(saved.unified.headers['5h'].utilization), 0)
  assert.equal(saved.unified.headers['5h'].status, 'active')
})

// #1312: Extra 5h stayed at the last window's 37% while one shared sampled_at
// moved to every new probe, next to official 100% for the window after it.
function seedEndedFiveHour(q, id, { at, endedAt }) {
  const acc = q.ensure({ account_id: id })
  acc.unified.headers = {
    '5h': {
      utilization: 0.37,
      reset: new Date(endedAt).toISOString(),
      status: 'allowed',
      sampled_at: new Date(at).toISOString(),
    },
    '7d': { utilization: 0.5, reset: futureReset(3 * 24 * 3600_000), status: 'allowed' },
    sampled_at: new Date(at).toISOString(),
  }
  acc.window_history = { '5h': { current: { reset: new Date(endedAt).toISOString(), used_ratio: 0.37 } } }
  q.repo.save(acc)
}

test('a probe after a 5h rollover marks the ended Extra window stale and keeps its own sample time', () => {
  const q = new AccountQuota({ dataDir: tmpDir(), config: {} })
  const H = 3600_000
  const now = Date.now()
  const lastRead = now - 4.5 * H
  const ended = now - 4.3 * H
  seedEndedFiveHour(q, 'acc-1312', { at: lastRead, endedAt: ended })
  const probedAt = new Date(now).toISOString()
  const nextReset = new Date(now + H).toISOString()
  q.ingestOAuthUsage('acc-1312', {
    ok: true,
    usage_status: 200,
    source: 'official-cc-usage',
    five_hour: { utilization: 100, status: 'rejected', resets_at: nextReset },
    seven_day: { utilization: 61, status: 'allowed', resets_at: futureReset(9 * 60_000) },
    probed_at: probedAt,
  })
  const acc = q.repo.get('acc-1312')
  assert.equal(acc.unified.official['5h'].utilization, 1)
  const h5 = acc.unified.headers['5h']
  assert.equal(h5.stale, true)
  assert.equal(h5.stale_reason, 'reset_elapsed')
  assert.notEqual(h5.utilization, 0.37)
  assert.equal(h5.sampled_at, new Date(lastRead).toISOString(), 'the ended reading keeps the time it was read')
  assert.equal(acc.unified.headers['7d'].utilization, 0.61)
  assert.equal(acc.unified.headers['7d'].sampled_at, probedAt)
  // The archive moves on to the window official reports and closes the old one at 37%.
  assert.deepEqual(acc.window_history['5h'].current, { reset: nextReset, used_ratio: 1 })
  assert.equal(acc.window_history['5h'].prev.used_ratio, 0.37)
  assert.equal(acc.window_history['5h'].prev.end, new Date(ended).toISOString())
})

test('a response naming only 7d does not refresh the 5h sample time', () => {
  const q = new AccountQuota({ dataDir: tmpDir(), config: {} })
  const H = 3600_000
  const now = Date.now()
  const reset5 = String(Math.floor((now + 2 * H) / 1000))
  q.ingestHeaders('acc-7d-only', {
    'anthropic-ratelimit-unified-5h-utilization': '0.2',
    'anthropic-ratelimit-unified-5h-reset': reset5,
    'anthropic-ratelimit-unified-7d-utilization': '0.4',
  })
  const first = q.repo.get('acc-7d-only').unified.headers['5h'].sampled_at
  assert.ok(first)
  const acc = q.repo.get('acc-7d-only')
  acc.unified.headers['5h'].sampled_at = new Date(now - 10 * 60_000).toISOString()
  q.repo.save(acc)
  q.ingestHeaders('acc-7d-only', { 'anthropic-ratelimit-unified-7d-utilization': '0.45' })
  const headers = q.repo.get('acc-7d-only').unified.headers
  assert.equal(headers['5h'].sampled_at, new Date(now - 10 * 60_000).toISOString())
  assert.equal(headers['5h'].utilization, 0.2)
  assert.equal(headers['7d'].utilization, 0.45)
  assert.ok(Date.parse(headers['7d'].sampled_at) >= now)
  assert.equal(headers.sampled_at, headers['7d'].sampled_at)
})

test('a new 5h reading does not inherit utilization from a window that already ended', () => {
  const q = new AccountQuota({ dataDir: tmpDir(), config: {} })
  const H = 3600_000
  const now = Date.now()
  seedEndedFiveHour(q, 'acc-carry', { at: now - 4.5 * H, endedAt: now - 4.3 * H })
  const nextReset = String(Math.floor((now + H) / 1000))
  q.ingestHeaders('acc-carry', {
    'anthropic-ratelimit-unified-5h-status': 'allowed',
    'anthropic-ratelimit-unified-5h-reset': nextReset,
  })
  const h5 = q.repo.get('acc-carry').unified.headers['5h']
  assert.equal(h5.utilization, null)
  assert.equal(parseResetMs(h5.reset), Number(nextReset) * 1000)
  assert.ok(Date.parse(h5.sampled_at) >= now)
})

test('complete usage may replace a profile-sourced tier', async () => {
  const quota = new AccountQuota({ dataDir: tmpDir(), config: {} })
  quota.ensure({ account_id: 'acct-profile', vm_id: 'vm-01' })
  quota.setAccountTier('acct-profile', 'pro', { source: 'profile' })
  quota.setAccountTier('acct-profile', 'max')
  assert.equal(quota.repo.get('acct-profile').unified.account_tier, 'pro')
  quota.ingestOAuthUsage('acct-profile', {
    ok: true,
    usage_status: 200,
    limits_present: true,
    usage_has_fable: true,
    seven_day_oi: { utilization: 0.2, resets_at: '2026-09-30T00:00:00Z' },
  })
  assert.equal(quota.repo.get('acct-profile').unified.account_tier, 'max')
  assert.equal(quota.repo.get('acct-profile').unified.account_tier_source, 'usage')
  quota.setAccountTier('acct-profile', 'max', { source: 'profile' })
  assert.equal(quota.repo.get('acct-profile').unified.account_tier, 'max')
})

test('a 限额查询 Fable hop that needs usage credits sets the same mark, and a Fable success lifts it', () => {
  const q = new AccountQuota({ dataDir: tmpDir(), config: {} })
  q.ensure({ account_id: 'a-probe-credits' })
  q.ingestOAuthUsage('a-probe-credits', {
    ok: true,
    usage_status: 200,
    limits_present: true,
    usage_has_fable: false,
    five_hour: { utilization: 0 },
    seven_day: { utilization: 10 },
    fable: { status: 429, ok: false, limited: true, error: 'Usage credits are required for this model.' },
  })
  const marked = q.repo.get('a-probe-credits').unified
  const key = marked.fable_credits_required.model
  assert.ok(marked.model_denied_until[key] > Date.now())
  q.ingestOAuthUsage('a-probe-credits', {
    ok: true,
    usage_status: 200,
    limits_present: true,
    five_hour: { utilization: 0 },
    seven_day: { utilization: 10 },
    fable: { status: 200, ok: true, limited: false, error: null },
  })
  const cleared = q.repo.get('a-probe-credits').unified
  assert.equal(cleared.fable_credits_required, undefined)
  assert.equal(cleared.model_denied_until[key], undefined)
})

test("a 限额查询 Fable success on a fallback version does not lift the first version's credits mark", () => {
  const q = new AccountQuota({ dataDir: tmpDir(), config: {} })
  q.ensure({ account_id: 'a-probe-fallback' })
  const usage = {
    ok: true,
    usage_status: 200,
    limits_present: true,
    five_hour: { utilization: 0 },
    seven_day: { utilization: 10 },
  }
  q.ingestOAuthUsage('a-probe-fallback', {
    ...usage,
    usage_has_fable: false,
    fable: {
      status: 429,
      ok: false,
      limited: true,
      model: 'claude-fable-5-2',
      error: 'Usage credits are required for this model.',
    },
  })
  const key52 = q.repo.get('a-probe-fallback').unified.fable_credits_required.model
  // 5.2 still needs credits; the hop fell back to 5.1, which answered.
  q.ingestOAuthUsage('a-probe-fallback', {
    ...usage,
    fable: { status: 200, ok: true, limited: false, error: null, model: 'claude-fable-5-1' },
  })
  const after = q.repo.get('a-probe-fallback').unified
  assert.ok(after.model_denied_until[key52] > Date.now(), 'the 5.2 mark stays')
  assert.equal(after.fable_credits_required?.model, key52)
})

test('a 限额查询 Fable hop marks every version that asked for usage credits, not only the last one tried', () => {
  const q = new AccountQuota({ dataDir: tmpDir(), config: {} })
  q.ensure({ account_id: 'a-probe-all' })
  const usage = {
    ok: true,
    usage_status: 200,
    limits_present: true,
    five_hour: { utilization: 0 },
    seven_day: { utilization: 10 },
  }
  const credits = (model) => ({
    status: 429,
    ok: false,
    limited: true,
    model,
    error: 'Usage credits are required for this model.',
  })
  const models = ['claude-fable-5-2', 'claude-fable-5-1', 'claude-fable-5']
  const ingest = (attempts) => {
    q.ingestOAuthUsage('a-probe-all', { ...usage, fable: tierFromFableAttempts(attempts).fable })
    return q.repo.get('a-probe-all').unified
  }
  const all = ingest(models.map(credits))
  assert.equal(Object.keys(all.model_denied_until).length, 3)
  assert.match(all.fable_credits_required.model, /fable-5-2/, 'the mark names the newest version')

  // 5.2 still needs credits, 5.1 answers: only 5.1 is lifted.
  const next = ingest([credits(models[0]), { status: 200, ok: true, limited: false, error: null, model: models[1] }])
  const denied = Object.keys(next.model_denied_until)
  assert.equal(denied.length, 2)
  assert.ok(!denied.some((key) => /fable-5-1/.test(key)))
})

test('AccountQuota drops ROW_NUMBER full-table scan, maintains bounded 5-entry ring, and caches snapshot() for 200ms', () => {
  const dir = tmpDir()
  const q = new AccountQuota({ dataDir: dir, config: {} })
  assert.equal(q._batchAllocsStmt, undefined, 'ROW_NUMBER() full-table scan statement must be removed')

  for (let i = 1; i <= 8; i += 1) {
    q.ingestHeaders(
      'ring-acc',
      {
        'anthropic-ratelimit-unified-5h-utilization': String(i / 10),
        'anthropic-ratelimit-unified-5h-status': 'allowed',
      },
      { input_tokens: i * 10, output_tokens: i },
    )
  }
  let listCalls = 0
  const origList = q.repo.list.bind(q.repo)
  q.repo.list = (...a) => {
    listCalls += 1
    return origList(...a)
  }

  const s1 = q.snapshot()
  const s2 = q.snapshot()
  assert.equal(listCalls, 1, 'second snapshot() within 200ms must hit short TTL cache')
  const a1 = s1.accounts.find((a) => a.account_id === 'ring-acc')
  assert.equal(a1.recent_allocations.length, 5, 'bounded recent allocation ring keeps top 5 entries')
  assert.equal(a1.recent_allocations[0].util_5h, 0.8, 'newest allocation must be first in ring')
  assert.equal(a1.recent_allocations[4].util_5h, 0.4)
  assert.equal(s2.accounts.find((a) => a.account_id === 'ring-acc').recent_allocations.length, 5)

  // Reopen cold instance -> hydrates once via indexed per-account statement, then serves from ring/cache
  const q2 = new AccountQuota({ dataDir: dir, config: {} })
  const reopened = q2.snapshot().accounts.find((a) => a.account_id === 'ring-acc')
  assert.equal(reopened.recent_allocations.length, 5)
  assert.equal(reopened.recent_allocations[0].util_5h, 0.8)
})

test('AccountQuota PG Dirty-Set async flusher eliminates sync writes, updates L1+Redis Hash, flushes UNNEST batches, and escalates 429 immediately', async (t) => {
  const { closeCacheRuntime, initCacheRuntime } = await import('../../src/lib/cache/index.mjs')
  const dir = tmpDir()
  t.after(async () => {
    await closeCacheRuntime()
    fs.rmSync(dir, { recursive: true, force: true })
  })

  await closeCacheRuntime()
  const rt = await initCacheRuntime({ redisConfig: null })
  const redisHashes = new Map()
  const fakeRedis = {
    hset: async (key, fields) => {
      redisHashes.set(key, { ...(redisHashes.get(key) || {}), ...fields })
      return 1
    },
    expire: async () => 1,
    pipeline: () => {
      const ops = []
      const p = {
        hset: (key, fields) => (ops.push(['hset', key, fields]), p),
        expire: (key, ttl) => (ops.push(['expire', key, ttl]), p),
        exec: async () => {
          for (const [cmd, key, val] of ops) {
            if (cmd === 'hset') redisHashes.set(key, { ...(redisHashes.get(key) || {}), ...val })
          }
          return ops.map(() => [null, 'OK'])
        },
      }
      return p
    },
    publish: async () => 0,
    del: async () => 1,
    incr: async () => 1,
    quit: async () => 'OK',
  }
  rt.client.redis = fakeRedis
  rt.client.redisReady = true

  let failNextQuery = false
  const pgQueries = []
  const mockPgPool = {
    query: async (sql, params) => {
      pgQueries.push({ sql, params })
      if (failNextQuery) {
        failNextQuery = false
        throw new Error('synthetic pg quota flush error')
      }
      if (/SELECT \* FROM accounts ORDER BY id/i.test(sql)) {
        return {
          rows: [
            {
              id: 'pg-a1',
              vm_id: 'vm-1',
              email: 'a1@test',
              name: 'pg-a1',
              platform: 'claude',
              type: 'oauth',
              status: 'active',
              concurrency: 2,
              concurrency_override: 0,
              max_rpm: 0,
              rpm_override: 0,
              requests: 1,
              tokens_in: 100,
              tokens_out: 20,
              cache_read_tokens: 0,
              cache_creation_tokens: 0,
              extra: JSON.stringify({ unified: { '5h': { utilization: 0.2, status: 'allowed', reset: null } } }),
              updated_at: new Date().toISOString(),
            },
          ],
        }
      }
      if (/CROSS JOIN LATERAL/i.test(sql)) {
        return {
          rows: [
            {
              account_id: 'pg-a1',
              at: new Date().toISOString(),
              source: 'headers',
              util_5h: 0.2,
              util_7d: 0.1,
              status_5h: 'allowed',
              status_7d: 'allowed',
              claim: null,
              tokens_in: 100,
              tokens_out: 20,
            },
          ],
        }
      }
      return { rows: [] }
    },
  }

  const q = new AccountQuota({
    dataDir: dir,
    config: { quota: { safety_ratio: 0.85, block_on_5h: true, block_on_7d: true } },
    accounts: [{ account_id: 'pg-a1', vm_id: 'vm-1', email: 'a1@test' }],
    pgPool: mockPgPool,
    quotaFlushIntervalMs: 60_000,
  })
  // Spy on sync repo writes to prove 0 main-thread sync DB writes during steady-state ingestHeaders
  let syncSaves = 0
  let syncAllocs = 0
  let syncWinWrites = 0
  const origSave = q.repo.save
  const origAddAlloc = q.repo.addAllocation
  q.repo.save = (...a) => {
    syncSaves += 1
    return origSave(...a)
  }
  q.repo.addAllocation = (...a) => {
    syncAllocs += 1
    return origAddAlloc(...a)
  }
  q.attachRuntimeRepo({
    db: { engine: 'postgres' },
    updateWindow: () => {
      syncWinWrites += 1
    },
  })

  const resetIso = futureReset(3 * 3600_000)
  q.ingestHeaders(
    'pg-a1',
    {
      'anthropic-ratelimit-unified-5h-utilization': '0.35',
      'anthropic-ratelimit-unified-5h-status': 'allowed',
      'anthropic-ratelimit-unified-5h-reset': resetIso,
    },
    { input_tokens: 250, output_tokens: 50 },
  )
  assert.equal(syncSaves, 0, 'steady-state PG ingestHeaders must not run sync repo.save')
  assert.equal(syncAllocs, 0, 'steady-state PG ingestHeaders must not run sync repo.addAllocation')
  assert.equal(syncWinWrites, 0, 'steady-state PG ingestHeaders must defer session window write')
  assert.equal(q.quotaFlushStats().pendingAccounts, 1)
  assert.equal(q.quotaFlushStats().pendingAllocs, 1)
  assert.equal(q.quotaFlushStats().pendingWindows, 1)
  assert.equal(q.getAccountCached('pg-a1').requests, 1)
  assert.equal(q.snapshot().accounts.find((a) => a.account_id === 'pg-a1').unified['5h'].utilization, 0.35)
  await Promise.resolve()
  assert.equal(redisHashes.get('vm2api:quota:acct:pg-a1')?.util_5h, '0.35', 'Redis Hash must update in-place')

  // Failure re-queues dirty entries (0 data loss)
  failNextQuery = true
  const failed = await q.flushQuota()
  assert.ok(failed.failed > 0)
  assert.equal(q.quotaFlushStats().pendingAccounts, 1, 'failed flush must restore dirty accounts')
  assert.equal(q.quotaFlushStats().pendingAllocs, 1, 'failed flush must restore pending allocs')

  // Successful flush drains accounts + window + account_runtime + account_allocations via async UNNEST
  // without thrashing cross-instance SchedulerSnapshotCache / DashboardCache revisions
  const revBeforeRoutineFlush = rt.scheduler.revision
  pgQueries.length = 0
  const ok = await q.flushQuota()
  assert.equal(ok.failed, 0)
  assert.equal(ok.flushedAccounts, 1)
  assert.equal(ok.flushedWindows, 1)
  assert.equal(ok.flushedAllocs, 1)
  assert.equal(
    rt.scheduler.revision,
    revBeforeRoutineFlush,
    'routine periodic flushQuota() must not broadcast structural accounts invalidation',
  )
  assert.ok(pgQueries.some((qObj) => /INSERT INTO accounts[\s\S]*UNNEST/i.test(qObj.sql)))
  assert.ok(pgQueries.some((qObj) => /INSERT INTO account_runtime[\s\S]*UNNEST/i.test(qObj.sql)))
  assert.ok(pgQueries.some((qObj) => /INSERT INTO account_allocations[\s\S]*UNNEST/i.test(qObj.sql)))

  // snapshotAsync uses async pgPool + indexed CROSS JOIN LATERAL (zero ROW_NUMBER())
  pgQueries.length = 0
  const snapAsync = await q.snapshotAsync({ fresh: true })
  assert.equal(snapAsync.accounts.length, 1)
  assert.ok(pgQueries.some((qObj) => /CROSS JOIN LATERAL/i.test(qObj.sql)))
  assert.equal(
    pgQueries.some((qObj) => /ROW_NUMBER/i.test(qObj.sql)),
    false,
    'PG snapshot must never run ROW_NUMBER() full-table scan',
  )

  // High-risk 429 / exhausted immediately bumps scheduler revision & triggers async flush
  const revBefore = rt.scheduler.revision
  pgQueries.length = 0
  q.ingestHeaders(
    'pg-a1',
    {
      'anthropic-ratelimit-unified-5h-utilization': '1',
      'anthropic-ratelimit-unified-5h-status': 'rejected',
    },
    null,
    { exhausted: true, status: 429, countRequest: false },
  )
  assert.ok(
    rt.scheduler.revision > revBefore,
    '429/exhausted must immediately trigger cross-instance scheduler invalidation',
  )
  await q.close()
  assert.equal(q.quotaFlushStats().pendingAccounts, 0)
  assert.ok(pgQueries.some((qObj) => /INSERT INTO accounts[\s\S]*UNNEST/i.test(qObj.sql)))
})
