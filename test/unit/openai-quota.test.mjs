import { test } from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import {
  extraFromRateLimit,
  parseResetCreditDetails,
  mergeResetCredits,
  buildOpenaiQuotaHeaders,
  queryOpenaiQuota,
  resetOpenaiQuota,
  needsStaleCodexCreditsRefresh,
  refreshStaleCodexCreditsForVm,
  resetStaleCodexCreditsRefreshState,
  CODEX_CREDITS_REFRESH_COOLDOWN_MS,
  CHATGPT_USAGE_URL,
  CHATGPT_RESET_CREDITS_URL,
  CHATGPT_RESET_CONSUME_URL,
} from '../../src/lib/oauth/openai-quota.mjs'
import { CODEX_OAUTH_TOKEN_URL, CODEX_USER_AGENT } from '../../src/lib/protocol/codex-models.mjs'
import { persistCodexQuotaSnapshot } from '../../src/lib/vm/codex-slot.mjs'
import { CODEX_CREDITS_TTL_MS } from '../../src/lib/protocol/codex-usage.mjs'
import {
  evaluateOpenAIQuotaGate,
  effectiveOpenAIPolicy,
  mergeOpenAIQuotaPolicy,
} from '../../src/lib/pool/openai-quota-policy.mjs'

test('OpenAI local quota gate blocks equality without inventing a reset and recovers after reset', () => {
  const now = Date.parse('2026-10-06T00:00:00.000Z')
  const reset = new Date(now + 60_000).toISOString()
  const vm = {
    codex: {
      extra: {
        codex_5h_used_percent: 80,
        codex_5h_reset_at: reset,
        codex_7d_used_percent: 10,
        codex_7d_reset_at: reset,
      },
    },
  }
  assert.equal(evaluateOpenAIQuotaGate(vm, { limit_5h: 0.8, limit_7d: 1 }, now).reason, 'quota_5h_local')
  assert.equal(evaluateOpenAIQuotaGate(vm, { limit_5h: 0.81, limit_7d: 1 }, now).limited, false)
  const unknownReset = evaluateOpenAIQuotaGate(
    { codex: { extra: { codex_5h_used_percent: 80 } } },
    { limit_5h: 0.8 },
    now,
  )
  assert.equal(unknownReset.limited, true)
  assert.equal(unknownReset.until, null)
  assert.equal(
    evaluateOpenAIQuotaGate(
      { codex: { extra: { codex_5h_used_percent: 100, codex_5h_reset_at: new Date(now - 1).toISOString() } } },
      { limit_5h: 0.8 },
      now,
    ).limited,
    false,
  )
})

test('OpenAI policy pins and null-reset inheritance remain platform-local', () => {
  const global = mergeOpenAIQuotaPolicy({}, { max_concurrency: 8, max_rpm: 120, max_sessions: 4 })
  assert.deepEqual(effectiveOpenAIPolicy({ policy: { maxConcurrency: 3, concurrencyOverride: true } }, global), {
    max_concurrency: 3,
    max_rpm: 120,
    max_sessions: 4,
    concurrency_override: true,
    rpm_override: false,
    sessions_override: false,
  })
  assert.equal(effectiveOpenAIPolicy({ policy: { maxSessions: 0, sessionsOverride: false } }, global).max_sessions, 4)
  assert.equal(effectiveOpenAIPolicy({ policy: { maxSessions: 6, sessionsOverride: true } }, global).max_sessions, 6)
})

test('extraFromRateLimit maps shorter window to 5h', () => {
  const extra = extraFromRateLimit({
    primary_window: {
      used_percent: 6,
      limit_window_seconds: 18000,
      reset_after_seconds: 100,
      reset_at: 1_800_000_000,
    },
    secondary_window: {
      used_percent: 34,
      limit_window_seconds: 604800,
      reset_after_seconds: 200,
      reset_at: 1_800_100_000,
    },
  })
  assert.equal(extra.codex_5h_used_percent, 6)
  assert.equal(extra.codex_7d_used_percent, 34)
  assert.equal(extra.codex_5h_window_minutes, 300)
  assert.equal(extra.codex_7d_window_minutes, 10080)
})

test('parseResetCreditDetails accepts array and object containers', () => {
  const listed = parseResetCreditDetails([
    { expiresAt: '2026-07-04T04:05:06Z', reset_type: 'codex_rate_limits', status: 'available' },
    { expires_at: '2026-07-05T00:00:00Z', resetType: 'other' },
  ])
  assert.equal(listed.available_count, 1)
  assert.equal(listed.credits[0].expires_at, '2026-07-04T04:05:06Z')

  const boxed = parseResetCreditDetails({
    available_count: 2,
    credits: [{ expires_at: '2026-07-04T04:05:06Z', reset_type: 'codex_rate_limits', status: 'available' }],
  })
  assert.equal(boxed.available_count, 2)
  assert.equal(boxed.credits.length, 1)
})

test('mergeResetCredits prefers detail count and expiration list', () => {
  const merged = mergeResetCredits(
    { available_count: 1, credits: [] },
    {
      available_count: 2,
      credits: [{ expires_at: '2026-07-04T04:05:06Z' }, { expires_at: '2026-07-05T00:00:00Z' }],
      list_present: true,
    },
  )
  assert.equal(merged.available_count, 2)
  assert.equal(merged.credits.length, 2)
})

test('quota headers carry Codex originator and account id', () => {
  const headers = buildOpenaiQuotaHeaders({ accessToken: 'tok', accountId: 'acc-1' })
  assert.equal(headers.authorization, 'Bearer tok')
  assert.equal(headers['chatgpt-account-id'], 'acc-1')
  assert.equal(headers.originator, 'Codex Desktop')
  assert.equal(headers['openai-beta'], 'codex-1')
})

test('quota headers use the access token account when imported metadata has no account id', () => {
  const payload = Buffer.from(
    JSON.stringify({ 'https://api.openai.com/auth': { chatgpt_account_id: 'account-from-token' } }),
  ).toString('base64url')
  const headers = buildOpenaiQuotaHeaders({ accessToken: `header.${payload}.signature` })
  assert.equal(headers['chatgpt-account-id'], 'account-from-token')
  assert.equal(
    buildOpenaiQuotaHeaders({ accessToken: `header.${payload}.signature`, accountId: 'stale-account' })[
      'chatgpt-account-id'
    ],
    'account-from-token',
  )
})

test('quota headers carry the panel User-Agent only when one is given', () => {
  assert.equal(buildOpenaiQuotaHeaders({ accessToken: 'tok' })['user-agent'], undefined)
  assert.equal(buildOpenaiQuotaHeaders({ accessToken: 'tok', userAgent: '' })['user-agent'], undefined)
  assert.equal(
    buildOpenaiQuotaHeaders({ accessToken: 'tok', userAgent: 'panel-ua/9.9.9' })['user-agent'],
    'panel-ua/9.9.9',
  )
})

test('queryOpenaiQuota sends the panel User-Agent on probe and on the 401 token refresh, and none by default', async () => {
  const run = async (userAgent) => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-openai-quota-ua-'))
    writeGptSlot(root)
    const seen = []
    let usageCalls = 0
    const result = await queryOpenaiQuota({
      projectRoot: root,
      vmId: 'vm-codex-01',
      ...(userAgent === undefined ? {} : { userAgent }),
      fetchImpl: async (url, init = {}) => {
        const target = String(url)
        seen.push({ url: target, ua: init.headers?.['user-agent'] })
        if (target === CODEX_OAUTH_TOKEN_URL) {
          return {
            status: 200,
            json: async () => ({ access_token: 'at-new', refresh_token: 'rt-new', expires_in: 3600 }),
          }
        }
        if (target.startsWith(CHATGPT_USAGE_URL)) {
          usageCalls += 1
          if (usageCalls === 1) return { status: 401, json: async () => ({}) }
          return { status: 200, json: async () => ({ rate_limit: {} }) }
        }
        return { status: 200, json: async () => ({ credits: [] }) }
      },
    })
    assert.equal(result.ok, true)
    return seen
  }
  const custom = await run('panel-ua/9.9.9')
  const token = custom.filter((c) => c.url === CODEX_OAUTH_TOKEN_URL)
  const probes = custom.filter((c) => c.url.startsWith(CHATGPT_USAGE_URL))
  assert.equal(token.length, 1)
  assert.equal(probes.length, 2)
  assert.deepEqual(
    [...token, ...probes].map((c) => c.ua),
    Array(3).fill('panel-ua/9.9.9'),
  )
  const dflt = await run(undefined)
  assert.deepEqual(
    dflt.filter((c) => c.url.startsWith(CHATGPT_USAGE_URL)).map((c) => c.ua),
    [undefined, undefined],
  )
  assert.equal(dflt.find((c) => c.url === CODEX_OAUTH_TOKEN_URL).ua, CODEX_USER_AGENT)
})

function writeGptSlot(root, id = 'vm-codex-01') {
  const dir = path.join(root, 'vms', id)
  fs.mkdirSync(dir, { recursive: true })
  fs.writeFileSync(
    path.join(root, 'vms', `${id}.json`),
    JSON.stringify({
      id,
      platform: 'openai',
      family: 'codex',
      proxy: { url: 'socks5h://127.0.0.1:1080' },
      codex: { has_access: true, has_refresh: true, chatgpt_account_id: 'acc-1' },
    }),
  )
  fs.writeFileSync(
    path.join(dir, 'codex-credentials.json'),
    JSON.stringify({
      accounts: [{ id: 'codex', access_token: 'at', refresh_token: 'rt', chatgpt_account_id: 'acc-1' }],
    }),
  )
}

test('queryOpenaiQuota persists 5h/7d extra and reset credits', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-openai-quota-'))
  writeGptSlot(root)
  const seen = []
  const result = await queryOpenaiQuota({
    projectRoot: root,
    vmId: 'vm-codex-01',
    fetchImpl: async (url) => {
      seen.push(String(url))
      if (String(url).startsWith(CHATGPT_USAGE_URL)) {
        return {
          status: 200,
          json: async () => ({
            rate_limit: {
              primary_window: {
                used_percent: 12,
                limit_window_seconds: 18000,
                reset_after_seconds: 60,
                reset_at: 1_800_000_000,
              },
              secondary_window: {
                used_percent: 40,
                limit_window_seconds: 604800,
                reset_after_seconds: 120,
                reset_at: 1_800_100_000,
              },
            },
            rate_limit_reset_credits: { available_count: 1 },
          }),
        }
      }
      if (String(url).startsWith(CHATGPT_RESET_CREDITS_URL)) {
        return {
          status: 200,
          json: async () => [
            { expiresAt: '2026-07-04T04:05:06Z', reset_type: 'codex_rate_limits', status: 'available' },
          ],
        }
      }
      throw new Error(`unexpected ${url}`)
    },
  })
  assert.equal(result.ok, true)
  assert.equal(result.quota.utilization_5h, 0.12)
  assert.equal(result.quota.utilization_7d, 0.4)
  assert.equal(result.reset_credits.available_count, 1)
  assert.equal(result.reset_credits.credits[0].expires_at, '2026-07-04T04:05:06Z')
  assert.ok(seen.includes(CHATGPT_USAGE_URL) || seen.some((u) => u.startsWith(CHATGPT_USAGE_URL)))
  const vm = JSON.parse(fs.readFileSync(path.join(root, 'vms', 'vm-codex-01.json'), 'utf8'))
  assert.equal(vm.codex.extra.codex_5h_used_percent, 12)
  assert.equal(vm.codex.reset_credits.available_count, 1)
})

test('resetOpenaiQuota posts redeem_request_id then re-queries', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-openai-reset-'))
  writeGptSlot(root)
  const calls = []
  const result = await resetOpenaiQuota({
    projectRoot: root,
    vmId: 'vm-codex-01',
    fetchImpl: async (url, init = {}) => {
      calls.push({ url: String(url), method: init.method || 'GET', body: init.body })
      if (String(url) === CHATGPT_RESET_CONSUME_URL) {
        return { status: 200, json: async () => ({ code: 'ok', windows_reset: 2 }) }
      }
      if (String(url).startsWith(CHATGPT_USAGE_URL)) {
        return {
          status: 200,
          json: async () => ({
            rate_limit: {
              primary_window: {
                used_percent: 0,
                limit_window_seconds: 18000,
                reset_after_seconds: 10,
                reset_at: 1_800_000_000,
              },
              secondary_window: {
                used_percent: 1,
                limit_window_seconds: 604800,
                reset_after_seconds: 20,
                reset_at: 1_800_100_000,
              },
            },
            rate_limit_reset_credits: { available_count: 0, credits: [] },
          }),
        }
      }
      return { status: 200, json: async () => ({ available_count: 0, credits: [] }) }
    },
  })
  assert.equal(result.ok, true)
  assert.equal(result.windows_reset, 2)
  assert.equal(result.quota.utilization_5h, 0)
  const consume = calls.find((c) => c.url === CHATGPT_RESET_CONSUME_URL)
  assert.equal(consume.method, 'POST')
  const body = JSON.parse(consume.body)
  assert.match(body.redeem_request_id, /^[0-9a-f-]{36}$/i)
})

test('queryOpenaiQuota rejects Claude slots', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-openai-claude-'))
  fs.mkdirSync(path.join(root, 'vms'), { recursive: true })
  fs.writeFileSync(
    path.join(root, 'vms', 'vm-01.json'),
    JSON.stringify({ id: 'vm-01', platform: 'anthropic', family: 'claude' }),
  )
  const result = await queryOpenaiQuota({
    projectRoot: root,
    vmId: 'vm-01',
    fetchImpl: async () => ({ status: 200, json: async () => ({}) }),
  })
  assert.equal(result.ok, false)
  assert.equal(result.error, 'not_gpt_slot')
})

test('persistCodexQuotaSnapshot keeps expiration list', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-snap-'))
  writeGptSlot(root)
  persistCodexQuotaSnapshot(root, 'vm-codex-01', {
    extra: { codex_5h_used_percent: 8, codex_7d_used_percent: 20 },
    resetCredits: { available_count: 1, credits: [{ expires_at: '2026-07-04T04:05:06Z' }] },
  })
  const vm = JSON.parse(fs.readFileSync(path.join(root, 'vms', 'vm-codex-01.json'), 'utf8'))
  assert.equal(vm.codex.extra.codex_5h_used_percent, 8)
  assert.equal(vm.codex.reset_credits.credits[0].expires_at, '2026-07-04T04:05:06Z')
})

test('persisted GPT quota survives summarizeVm and exposes plan_type', async () => {
  const { getVm, summarizeVm } = await import('../../src/lib/vm/vm-registry.mjs')
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-openai-summary-'))
  writeGptSlot(root)
  // Future-ish resets relative to the real clock keep this testing
  // summarization; hardcoded past resets are elapsed readings that the view
  // correctly drops.
  const reset5h = Math.floor(Date.now() / 1000) + 600
  const reset7d = Math.floor(Date.now() / 1000) + 6 * 86_400
  const result = await queryOpenaiQuota({
    projectRoot: root,
    vmId: 'vm-codex-01',
    fetchImpl: async (url) => {
      if (String(url).startsWith(CHATGPT_RESET_CREDITS_URL)) return { status: 200, json: async () => ({ credits: [] }) }
      return {
        status: 200,
        json: async () => ({
          plan_type: 'team',
          rate_limit: {
            allowed: false,
            limit_reached: true,
            primary_window: { used_percent: 100, limit_window_seconds: 18000, reset_at: reset5h },
            secondary_window: { used_percent: 16, limit_window_seconds: 604800, reset_at: reset7d },
          },
        }),
      }
    },
  })
  assert.equal(result.ok, true)
  assert.equal(result.plan_type, 'team')
  const s = summarizeVm(getVm(root, 'vm-codex-01'), root)
  assert.equal(s.utilization_5h, 1)
  assert.equal(s.utilization_7d, 0.16)
  assert.equal(s.reset_5h, new Date(reset5h * 1000).toISOString())
  assert.equal(s.reset_7d, new Date(reset7d * 1000).toISOString())
  assert.equal(s.status_5h, 'limited')
  assert.deepEqual(
    s.codex_usage.windows.map((w) => [w.id, w.used_percent]),
    [
      ['5h', 100],
      ['7d', 16],
    ],
  )
  assert.equal(s.plan_type, 'team')
})

test('raw primary/secondary quota and normalized views agree at local boundaries', () => {
  const now = Date.parse('2026-10-07T00:00:00Z')
  const vm = {
    codex: {
      extra: {
        codex_primary_used_percent: 50,
        codex_primary_window_minutes: 300,
        codex_secondary_used_percent: 70,
        codex_secondary_window_minutes: 10080,
      },
    },
  }
  const gate = evaluateOpenAIQuotaGate(vm, { limit_5h: 0.5, limit_7d: 0.6 }, now)
  assert.equal(gate.reason, 'quota_5h_local')
  assert.equal(gate.until, null)
  vm.codex.extra.codex_primary_reset_at = new Date(now - 1).toISOString()
  assert.equal(evaluateOpenAIQuotaGate(vm, { limit_5h: 0.5, limit_7d: 0.6 }, now).reason, 'quota_7d_local')
  assert.equal(evaluateOpenAIQuotaGate({ utilization_5h: 1.2 }, { limit_5h: 1 }, now).reason, 'quota_5h_local')
  assert.equal(evaluateOpenAIQuotaGate({ utilization_5h: null }, { limit_5h: 0.3 }, now).limited, false)
})

test('needsStaleCodexCreditsRefresh identifies only ready capped slots with expired spendable credits', () => {
  const now = Date.parse('2026-11-22T00:00:00Z')
  const staleAt = new Date(now - CODEX_CREDITS_TTL_MS - 60_000).toISOString()
  const freshAt = new Date(now - 60_000).toISOString()
  const resetAt = new Date(now + 3_600_000).toISOString()

  const baseVm = {
    id: 'vm-codex-stale',
    platform: 'openai',
    family: 'codex',
    status: 'running',
    schedulable: true,
    has_token: true,
    has_refresh: true,
    codex: {
      has_access: true,
      has_refresh: true,
      extra: {
        codex_5h_used_percent: 100,
        codex_5h_window_minutes: 300,
        codex_5h_reset_at: resetAt,
        codex_7d_used_percent: 16,
        codex_7d_window_minutes: 10080,
      },
      credits: {
        has_credits: true,
        unlimited: false,
        balance: '62408.90',
        fetched_at: staleAt,
      },
    },
  }

  assert.equal(needsStaleCodexCreditsRefresh(baseVm, null, now), true, '5h=100% + >10m stale positive credits')
  assert.equal(
    needsStaleCodexCreditsRefresh(
      {
        ...baseVm,
        codex: {
          ...baseVm.codex,
          extra: {
            codex_5h_used_percent: 20,
            codex_5h_window_minutes: 300,
            codex_7d_used_percent: 100,
            codex_7d_window_minutes: 10080,
            codex_7d_reset_at: resetAt,
          },
        },
      },
      null,
      now,
    ),
    true,
    '7d=100% + >10m stale positive credits',
  )
  assert.equal(
    needsStaleCodexCreditsRefresh(
      {
        ...baseVm,
        codex: {
          ...baseVm.codex,
          credits: { has_credits: false, unlimited: true, balance: null, fetched_at: staleAt },
        },
      },
      null,
      now,
    ),
    true,
    'stale unlimited credits',
  )
  assert.equal(
    needsStaleCodexCreditsRefresh(
      {
        ...baseVm,
        codex: {
          ...baseVm.codex,
          extra: { codex_5h_used_percent: 85, codex_5h_reset_at: resetAt, codex_7d_used_percent: 10 },
        },
      },
      { limit_5h: 0.8, limit_7d: 1 },
      now,
    ),
    true,
    'local quota gate + stale credits',
  )

  // Negative cases
  assert.equal(
    needsStaleCodexCreditsRefresh(
      { ...baseVm, codex: { ...baseVm.codex, credits: { ...baseVm.codex.credits, fetched_at: freshAt } } },
      null,
      now,
    ),
    false,
    'fresh credits do not need refresh',
  )
  assert.equal(
    needsStaleCodexCreditsRefresh(
      {
        ...baseVm,
        codex: {
          ...baseVm.codex,
          extra: { codex_5h_used_percent: 40, codex_5h_reset_at: resetAt, codex_7d_used_percent: 16 },
        },
      },
      null,
      now,
    ),
    false,
    'below-cap slot is already schedulable without refresh',
  )
  assert.equal(
    needsStaleCodexCreditsRefresh({ ...baseVm, codex: { ...baseVm.codex, credits: null } }, null, now),
    false,
    'no prior credits',
  )
  assert.equal(
    needsStaleCodexCreditsRefresh(
      {
        ...baseVm,
        codex: {
          ...baseVm.codex,
          credits: { has_credits: false, unlimited: false, balance: '0', fetched_at: staleAt },
        },
      },
      null,
      now,
    ),
    false,
    'exhausted prior credits',
  )
  assert.equal(
    needsStaleCodexCreditsRefresh({ ...baseVm, schedulable: false, schedule_manual: true }, null, now),
    false,
    'operator-disabled slot',
  )
  assert.equal(
    needsStaleCodexCreditsRefresh({ ...baseVm, schedule_hold: { reason: 'maintenance' } }, null, now),
    false,
    'maintenance hold',
  )
  assert.equal(
    needsStaleCodexCreditsRefresh(
      {
        ...baseVm,
        timezone: 'UTC',
        policy: { active_hours: { start: '08:00', end: '20:00', timezone: 'UTC' } },
      },
      null,
      now,
    ),
    false,
    'outside active schedule hours',
  )

  assert.equal(
    needsStaleCodexCreditsRefresh(
      { ...baseVm, node_cooldown: { until: now + 60_000, reason: 'rate_limited' } },
      null,
      now,
    ),
    false,
    'Rust node_cooldown block',
  )
})

test('refreshStaleCodexCreditsForVm deduplicates single-flight calls and throttles failures/null/exhausted credits', async (t) => {
  resetStaleCodexCreditsRefreshState()
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-stale-credits-refresh-'))
  t.after(() => {
    resetStaleCodexCreditsRefreshState()
    fs.rmSync(root, { recursive: true, force: true })
  })
  const now = Date.parse('2026-11-22T01:00:00Z')
  writeGptSlot(root, 'vm-sf')
  persistCodexQuotaSnapshot(root, 'vm-sf', {
    extra: {
      codex_5h_used_percent: 100,
      codex_5h_window_minutes: 300,
      codex_5h_reset_at: new Date(now + 3_600_000).toISOString(),
    },
    credits: {
      has_credits: true,
      unlimited: false,
      balance: '500.25',
      fetched_at: new Date(now - CODEX_CREDITS_TTL_MS - 60_000).toISOString(),
    },
    now: now - CODEX_CREDITS_TTL_MS - 60_000,
  })

  // 1. Single-flight deduplication across concurrent callers
  let usageCalls = 0
  let releaseFetch
  const gate = new Promise((resolve) => {
    releaseFetch = resolve
  })
  const slowSuccessFetch = async (url) => {
    if (String(url).startsWith(CHATGPT_USAGE_URL)) {
      usageCalls += 1
      await gate
      return {
        status: 200,
        json: async () => ({
          rate_limit: {
            primary_window: { used_percent: 100, limit_window_seconds: 18000, reset_after_seconds: 3600 },
            secondary_window: { used_percent: 16, limit_window_seconds: 604800, reset_after_seconds: 86400 },
          },
          rate_limit_reset_credits: { available_count: 0 },
          credits: { has_credits: true, unlimited: false, balance: '498.50' },
        }),
      }
    }
    if (String(url).startsWith(CHATGPT_RESET_CREDITS_URL)) return { status: 200, json: async () => [] }
    throw new Error(`unexpected ${url}`)
  }

  const p1 = refreshStaleCodexCreditsForVm(root, 'vm-sf', { fetchImpl: slowSuccessFetch, now })
  const p2 = refreshStaleCodexCreditsForVm(root, 'vm-sf', { fetchImpl: slowSuccessFetch, now })
  const p3 = refreshStaleCodexCreditsForVm(root, 'vm-sf', { fetchImpl: slowSuccessFetch, now })
  await new Promise((resolve) => setImmediate(resolve))
  assert.equal(usageCalls, 1, 'concurrent refreshes share one upstream /wham/usage call')
  releaseFetch()
  const [r1, r2, r3] = await Promise.all([p1, p2, p3])
  assert.equal(r1.spendable, true)
  assert.equal(r2.spendable, true)
  assert.equal(r3.spendable, true)
  assert.equal(usageCalls, 1)

  // 2. Cooldown throttling on upstream error, credits: null, and exhausted credits
  let failCalls = 0
  const errorFetch = async () => {
    failCalls += 1
    return { status: 502, json: async () => ({ error: 'bad_gateway' }) }
  }
  const failed = await refreshStaleCodexCreditsForVm(root, 'vm-sf', { fetchImpl: errorFetch, now })
  assert.equal(failed.ok, false)
  assert.equal(failed.spendable, false)
  assert.equal(failed.cooldownUntil, now + CODEX_CREDITS_REFRESH_COOLDOWN_MS)
  assert.equal(failCalls, 1)

  const throttled = await refreshStaleCodexCreditsForVm(root, 'vm-sf', {
    fetchImpl: errorFetch,
    now: now + 10_000,
  })
  assert.equal(throttled.skipped, 'cooldown')
  assert.equal(failCalls, 1, 'cooldown prevents /wham/usage spam')

  // Past TTL + cooldown: credits: null also triggers cooldown because old credits remain on disk
  let nullCalls = 0
  const nullCreditsFetch = async (url) => {
    if (String(url).startsWith(CHATGPT_USAGE_URL)) {
      nullCalls += 1
      return {
        status: 200,
        json: async () => ({
          rate_limit: {
            primary_window: { used_percent: 100, limit_window_seconds: 18000, reset_after_seconds: 3600 },
          },
          credits: null,
        }),
      }
    }
    return { status: 200, json: async () => [] }
  }
  const afterCooldown = now + CODEX_CREDITS_TTL_MS + CODEX_CREDITS_REFRESH_COOLDOWN_MS + 1
  const nullResult = await refreshStaleCodexCreditsForVm(root, 'vm-sf', {
    fetchImpl: nullCreditsFetch,
    now: afterCooldown,
  })
  assert.equal(nullResult.spendable, false)
  assert.equal(nullResult.error, 'credits_missing')
  assert.equal(nullCalls, 1)
  const throttledNull = await refreshStaleCodexCreditsForVm(root, 'vm-sf', {
    fetchImpl: nullCreditsFetch,
    now: afterCooldown + 1_000,
  })
  assert.equal(throttledNull.skipped, 'cooldown')
  assert.equal(nullCalls, 1)

  // Exhausted credits after reset helper
  resetStaleCodexCreditsRefreshState('vm-sf')
  let exhaustedCalls = 0
  const exhaustedFetch = async (url) => {
    if (String(url).startsWith(CHATGPT_USAGE_URL)) {
      exhaustedCalls += 1
      return {
        status: 200,
        json: async () => ({
          rate_limit: {
            primary_window: { used_percent: 100, limit_window_seconds: 18000, reset_after_seconds: 3600 },
          },
          credits: { has_credits: false, unlimited: false, balance: '0' },
        }),
      }
    }
    return { status: 200, json: async () => [] }
  }
  const exResult = await refreshStaleCodexCreditsForVm(root, 'vm-sf', {
    fetchImpl: exhaustedFetch,
    now: afterCooldown + 2_000,
  })
  assert.equal(exResult.spendable, false)
  assert.equal(exResult.error, 'credits_exhausted')
  assert.equal(exhaustedCalls, 1)
  const vmDisk = JSON.parse(fs.readFileSync(path.join(root, 'vms', 'vm-sf.json'), 'utf8'))
  assert.equal(needsStaleCodexCreditsRefresh(vmDisk, null, afterCooldown + 20 * 60_000), false)

  // 3. Aborted signal and expired deadline return immediately without hanging
  resetStaleCodexCreditsRefreshState('vm-sf')
  const neverFetch = () => new Promise(() => {})
  const expiredRes = await refreshStaleCodexCreditsForVm(root, 'vm-sf', {
    fetchImpl: neverFetch,
    now,
    deadline: now,
  })
  assert.equal(expiredRes.timedOut, true)

  const ac = new AbortController()
  const aborting = refreshStaleCodexCreditsForVm(root, 'vm-sf', {
    fetchImpl: neverFetch,
    now,
    deadline: now + 60_000,
    signal: ac.signal,
  })
  ac.abort()
  const abortedRes = await aborting
  assert.equal(abortedRes.aborted, true)

  // 4. Replacing slot credentials drops the previous credential's cooldown immediately
  resetStaleCodexCreditsRefreshState('vm-sf')
  persistCodexQuotaSnapshot(root, 'vm-sf', {
    extra: {
      codex_5h_used_percent: 100,
      codex_5h_window_minutes: 300,
      codex_5h_reset_at: new Date(now + 3_600_000).toISOString(),
    },
    credits: {
      has_credits: true,
      unlimited: false,
      balance: '10.00',
      fetched_at: new Date(now - CODEX_CREDITS_TTL_MS - 60_000).toISOString(),
    },
    now: now - CODEX_CREDITS_TTL_MS - 60_000,
  })
  const firstCredFail = await refreshStaleCodexCreditsForVm(root, 'vm-sf', { fetchImpl: errorFetch, now })
  assert.equal(firstCredFail.ok, false)
  fs.writeFileSync(
    path.join(root, 'vms', 'vm-sf', 'codex-credentials.json'),
    JSON.stringify({
      accounts: [{ id: 'codex', access_token: 'new-at', refresh_token: 'new-rt', chatgpt_account_id: 'acc-replaced' }],
    }),
  )
  const afterReplace = await refreshStaleCodexCreditsForVm(root, 'vm-sf', {
    fetchImpl: slowSuccessFetch,
    now: now + 5_000,
  })
  assert.equal(afterReplace.skipped, undefined)
  assert.equal(afterReplace.spendable, true)
})

test('extraFromRateLimit keeps 24h window and leaves 5h/7d null when secondary window is 0s (#1744)', async () => {
  const { buildCodexUsageView } = await import('../../src/lib/protocol/codex-usage.mjs')
  const extra = extraFromRateLimit({
    primary_window: {
      used_percent: 1,
      limit_window_seconds: 86400,
      reset_after_seconds: 3600,
    },
    secondary_window: {
      used_percent: 0,
      limit_window_seconds: 0,
      reset_after_seconds: 0,
    },
  })
  assert.equal(extra.codex_5h_used_percent, null)
  assert.equal(extra.codex_7d_used_percent, null)
  assert.equal(extra.codex_5h_window_minutes, null)
  assert.equal(extra.codex_7d_window_minutes, null)
  const view = buildCodexUsageView(extra)
  assert.deepEqual(
    view.windows.map(({ id, window_minutes, used_percent }) => ({ id, window_minutes, used_percent })),
    [{ id: '24h', window_minutes: 1440, used_percent: 1 }],
  )
})

test('persistCodexQuotaSnapshot backfills email and markCodexGrantDead ends active lifecycle', async (t) => {
  const { markCodexGrantDead, readCodexAccounts, setCodexSlotTrackers } = await import(
    '../../src/lib/vm/codex-slot.mjs'
  )
  const { createDatabase } = await import('../../src/lib/db/database.mjs')
  const { createSlotIdentityRegistry } = await import('../../src/lib/vm/slot-code.mjs')
  const { createCredentialLifecycleTracker } = await import('../../src/lib/stats/credential-lifecycle-tracker.mjs')
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'codex-email-lc-'))
  const db = createDatabase({ dbPath: path.join(root, 'test.db') })
  t.after(() => {
    setCodexSlotTrackers({})
    db.close()
    fs.rmSync(root, { recursive: true, force: true })
  })
  fs.mkdirSync(path.join(root, 'vms', 'vm-31'), { recursive: true })
  fs.writeFileSync(
    path.join(root, 'vms', 'vm-31.json'),
    JSON.stringify({
      id: 'vm-31',
      platform: 'openai',
      family: 'codex',
      status: 'running',
      schedulable: true,
      codex: { has_access: true, has_refresh: true, chatgpt_account_id: 'org-codex-1' },
    }),
  )
  fs.writeFileSync(
    path.join(root, 'vms', 'vm-31', 'codex-credentials.json'),
    JSON.stringify({
      accounts: [{ id: 'codex', access_token: 'at-1', refresh_token: 'rt-1', chatgpt_account_id: 'org-codex-1' }],
    }),
  )

  const slotRegistry = createSlotIdentityRegistry({ db })
  const lifecycleTracker = createCredentialLifecycleTracker({ db, slotRegistry, flushIntervalMs: 0 })
  slotRegistry.ensureSlot({ rawId: 'vm-31', provider: 'openai' })
  lifecycleTracker.onCredentialLoaded({
    slotId: 'vm-31',
    provider: 'openai',
    credentialKey: 'openai:org-codex-1',
    externalAccountId: 'org-codex-1',
  })
  setCodexSlotTrackers({ slotRegistry, lifecycleTracker })

  const updated = persistCodexQuotaSnapshot(root, 'vm-31', {
    planType: 'plus',
    email: 'codex-user@openai.test',
  })
  assert.equal(updated.codex.email, 'codex-user@openai.test')
  assert.equal(readCodexAccounts(root, 'vm-31')[0].email, 'codex-user@openai.test')
  assert.equal(slotRegistry.getBySlotId('vm-31').email, 'codex-user@openai.test')
  assert.equal(lifecycleTracker.getSlotLifecycleSummary('vm-31').email, 'codex-user@openai.test')

  markCodexGrantDead(root, 'vm-31', { description: 'token_revoked', status: 401 })
  assert.equal(lifecycleTracker.getSlotLifecycleSummary('vm-31'), null)
  const detail = lifecycleTracker.getSlotLifecycleDetail('vm-31')
  assert.equal(detail.credential_history[0].status, 'revoked')
  assert.equal(detail.credential_history[0].end_reason, 'oauth_revoked')
})

test('queryOpenaiQuota and resetOpenaiQuota route via ABI 2 shared kernel ops, retry 409 gen mismatch, and park 401 reauth_required', async (t) => {
  const http = await import('node:http')
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-openai-shared-ops-'))
  const sockDir = fs.mkdtempSync(path.join(os.tmpdir(), 'k-oq-'))
  const socketPath = path.join(sockDir, 'shared.sock')
  const token = 'tok-shared-quota'
  t.after(() => {
    fs.rmSync(root, { recursive: true, force: true })
    fs.rmSync(sockDir, { recursive: true, force: true })
  })
  writeGptSlot(root, 'vm-sh-q')
  const credPath = path.join(root, 'vms', 'vm-sh-q', 'codex-credentials.json')
  const credBefore = fs.readFileSync(credPath, 'utf8')

  const seen = []
  let mode = 'normal'
  let usageGenFailures = 1
  const server = http.createServer((req, res) => {
    let raw = ''
    req.on('data', (chunk) => {
      raw += chunk
    })
    req.on('end', () => {
      assert.equal(req.headers['x-kin-internal-token'], token)
      const body = raw ? JSON.parse(raw) : {}
      seen.push({ url: req.url, body })
      if (mode === 'reauth' && req.url.endsWith('/ops/usage')) {
        res.writeHead(401, { 'content-type': 'application/json', 'x-kin-upstream-sent': '1' })
        res.end(JSON.stringify({ error: { code: 'reauth_required', message: 'refresh token revoked' } }))
        return
      }
      if (req.url.endsWith('/ops/usage')) {
        if (usageGenFailures > 0 && body.env_generation === 1) {
          usageGenFailures -= 1
          res.writeHead(409, { 'content-type': 'application/json', 'x-kin-upstream-sent': '0' })
          res.end(JSON.stringify({ error: { code: 'account_generation_mismatch', message: 'stale gen' } }))
          return
        }
        res.writeHead(200, { 'content-type': 'application/json', 'x-kin-upstream-sent': '1' })
        res.end(
          JSON.stringify({
            plan_type: 'pro',
            email: 'shared-quota@openai.test',
            rate_limit: {
              allowed: true,
              limit_reached: false,
              primary_window: {
                used_percent: mode === 'after_reset' ? 0 : 42,
                limit_window_seconds: 18000,
                reset_after_seconds: 3600,
              },
              secondary_window: { used_percent: 12, limit_window_seconds: 604800, reset_after_seconds: 86400 },
            },
            rate_limit_reset_credits: { available_count: mode === 'after_reset' ? 0 : 1 },
          }),
        )
        return
      }
      if (req.url.endsWith('/ops/reset_credits')) {
        res.writeHead(200, { 'content-type': 'application/json', 'x-kin-upstream-sent': '1' })
        res.end(JSON.stringify({ available_count: mode === 'after_reset' ? 0 : 1, credits: [] }))
        return
      }
      if (req.url.endsWith('/ops/consume_credit')) {
        mode = 'after_reset'
        res.writeHead(200, { 'content-type': 'application/json', 'x-kin-upstream-sent': '1' })
        res.end(JSON.stringify({ ok: true, windows_reset: 2 }))
        return
      }
      res.writeHead(404)
      res.end()
    })
  })
  await new Promise((resolve) => server.listen(socketPath, resolve))
  t.after(() => {
    server.closeAllConnections?.()
    return new Promise((resolve) => server.close(resolve))
  })

  let upsertCount = 0
  const sharedKernel = {
    socketPath,
    token,
    accountRef: 'vm-sh-q',
    envGeneration: 1,
    upsertShared: async () => {
      upsertCount += 1
      return { ok: true, envGeneration: 2 }
    },
  }

  const q = await queryOpenaiQuota({ projectRoot: root, vmId: 'vm-sh-q', sharedKernel })
  assert.equal(q.ok, true)
  assert.equal(upsertCount, 1, '409 account_generation_mismatch with sent=0 triggers one upsert retry')
  assert.equal(q.quota.utilization_5h, 0.42)
  assert.equal(q.plan_type, 'pro')
  assert.equal(q.reset_credits.available_count, 1)

  const resetRes = await resetOpenaiQuota({
    projectRoot: root,
    vmId: 'vm-sh-q',
    sharedKernel: { ...sharedKernel, envGeneration: 2 },
  })
  assert.equal(resetRes.ok, true)
  assert.equal(resetRes.windows_reset, 2)
  assert.equal(resetRes.quota.utilization_5h, 0)
  const consumeCall = seen.find((c) => c.url === '/internal/v1/accounts/vm-sh-q/ops/consume_credit')
  assert.ok(consumeCall)
  assert.equal(consumeCall.body.env_generation, 2)
  assert.match(consumeCall.body.body?.redeem_request_id || '', /^[0-9a-f-]{36}$/i)

  // 401 reauth_required marks grant dead without mutating codex-credentials.json
  mode = 'reauth'
  const dead = await queryOpenaiQuota({
    projectRoot: root,
    vmId: 'vm-sh-q',
    sharedKernel: { ...sharedKernel, envGeneration: 2 },
  })
  assert.equal(dead.ok, false)
  assert.equal(dead.error, 'oauth_revoked')
  assert.equal(dead.reauth_required, true)
  const vmAfter = JSON.parse(fs.readFileSync(path.join(root, 'vms', 'vm-sh-q.json'), 'utf8'))
  assert.equal(vmAfter.unschedulable?.reason, 'oauth_revoked')
  assert.equal(
    fs.readFileSync(credPath, 'utf8'),
    credBefore,
    'single-writer: credentials file untouched on reauth_required',
  )
})
