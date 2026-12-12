import assert from 'node:assert/strict'
import test from 'node:test'
import {
  evaluateGeminiQuota,
  geminiSharedWindowQuotas,
  projectGeminiQuotaAccount,
  quotaRetryAfter,
  summarizeGeminiQuota,
} from '../../src/lib/gemini/quota-admission.mjs'
import { geminiSharedQuotaUtilPcts } from '../../src/lib/scheduler/scheduler-runtime.mjs'
import { indexAccountModelCatalog, resolveUpstreamModel } from '../../src/lib/gemini/model-catalog.mjs'

const now = Date.parse('2026-11-28T08:00:00Z')
const window = (id, remaining_fraction = 0, seconds = 60) => ({
  id,
  remaining_fraction,
  reset_at: new Date(now + seconds * 1000).toISOString(),
})
const account = (...windows) => ({ quota_groups: [{ name: 'Display name is not an identifier', windows }] })
const resolve = (id) =>
  resolveUpstreamModel(
    id,
    ['gemini-4-hydrogen-high', 'gemini-4-argon-high', 'claude-sonnet-4-6-high', 'gpt-oss-120b-medium'],
    { defaultEffort: 'high' },
  )
const gemini = resolve('gemini-4-hydrogen')

test('R6 bare account model still observes legacy effort quota exhaustion', () => {
  const data = {
    models: ['gemini-4-hydrogen'],
    quotas: [
      {
        model: 'gemini-4-hydrogen-high',
        remaining_fraction: 0,
        reset_at: '2099-01-01T00:00:00Z',
      },
    ],
  }
  for (const id of ['gemini-4-hydrogen-high', 'gemini-4-hydrogen(high)']) {
    const resolved = resolveUpstreamModel(id, data.models)
    assert.equal(resolved.resolvedEffort, 'high')
    assert.equal(evaluateGeminiQuota(data, resolved, now).exhausted, true, id)
  }
  assert.equal(
    evaluateGeminiQuota(data, resolveUpstreamModel('gemini-4-hydrogen', data.models, { requestedEffort: 'high' }), now)
      .exhausted,
    true,
  )
  assert.equal(
    evaluateGeminiQuota(data, resolveUpstreamModel('gemini-4-hydrogen-low', data.models), now).exhausted,
    false,
  )
})

test('group quota gates both windows, aliases and Argon while isolating Claude/GPT', () => {
  for (const period of ['5h', 'weekly']) {
    const data = account(window(`gemini-${period}`), window(`gemini-${period === '5h' ? 'weekly' : '5h'}`, 0.5))
    for (const id of ['gemini-4-hydrogen', 'models/gemini-4-hydrogen-high', 'gemini-4-argon-high']) {
      assert.equal(evaluateGeminiQuota(data, resolve(id), now).exhausted, true, id)
    }
    for (const id of ['anti-claude-sonnet-4-6-high', 'ag-gpt-oss-120b-medium']) {
      assert.equal(evaluateGeminiQuota(data, resolve(id), now).exhausted, false, id)
      assert.equal(evaluateGeminiQuota(account(window(`3p-${period}`)), resolve(id), now).exhausted, true)
    }
  }
  const argonOnly = account(window('gemini-argon-wtu-5h'))
  assert.equal(evaluateGeminiQuota(argonOnly, gemini, now).exhausted, false)
  assert.equal(evaluateGeminiQuota(argonOnly, resolve('gemini-4-argon-high'), now).exhausted, true)
})

test('catalog quota group takes precedence over inferred model group', () => {
  const data = {
    ...account(window('gemini-argon-wtu-weekly')),
    model_catalog: [{ id: 'gemini-4-hydrogen-high', provider: 'google', quota_group: 'gemini-argon-wtu' }],
  }
  const resolved = resolveUpstreamModel('gemini-4-hydrogen-high', ['gemini-4-hydrogen-high'], {
    catalogIndex: indexAccountModelCatalog(data),
  })
  assert.equal(evaluateGeminiQuota(data, resolved, now).exhausted, true)
})

test('unknown quota values and unknown windows do not suspend accounts', () => {
  for (const value of [null, undefined, '', '0', false, NaN, -1, 0.5]) {
    assert.equal(
      evaluateGeminiQuota(account({ ...window('gemini-5h'), remaining_fraction: value }), gemini, now).exhausted,
      false,
      String(value),
    )
    assert.equal(
      evaluateGeminiQuota({ quotas: [{ model: gemini.upstreamModel, remaining_fraction: value }] }, gemini, now)
        .exhausted,
      false,
    )
  }
  for (const data of [{}, { quotas: null, quota_groups: {} }, account(window('unknown-5h')), account(null)]) {
    assert.equal(evaluateGeminiQuota(data, gemini, now).exhausted, false)
  }
})

test('reset or positive refresh restores admission; absent reset blocks only the applicable bucket', () => {
  const data = account(window('gemini-5h'))
  assert.equal(evaluateGeminiQuota(data, gemini, now + 60_000).exhausted, false)
  data.quota_groups[0].windows[0].remaining_fraction = 0.2
  assert.equal(evaluateGeminiQuota(data, gemini, now).exhausted, false)
  for (const reset_at of [null, '', 'invalid']) {
    const state = evaluateGeminiQuota(account({ id: 'gemini-5h', remaining_fraction: 0, reset_at }), gemini, now)
    assert.deepEqual(state, { exhausted: true, resetAt: null })
    assert.equal(quotaRetryAfter([state], now), null)
  }
})

test('per-model quota normalizes aliases without widening effort-specific exhaustion', () => {
  for (const model of ['gemini-4-hydrogen', 'models/gemini-4-hydrogen-high', 'gemini-4-hydrogen(high)']) {
    assert.equal(evaluateGeminiQuota({ quotas: [{ model, remaining_fraction: 0 }] }, gemini, now).exhausted, true)
  }
  assert.equal(
    evaluateGeminiQuota({ quotas: [{ model: 'gemini-4-hydrogen-medium', remaining_fraction: 0 }] }, gemini, now)
      .exhausted,
    false,
  )
})

test('retry waits for all windows on one account, then selects earliest known account recovery', () => {
  const first = evaluateGeminiQuota(account(window('gemini-5h', 0, 60), window('gemini-weekly', 0, 120)), gemini, now)
  const second = evaluateGeminiQuota(account(window('gemini-5h', 0, 90)), gemini, now)
  assert.equal(quotaRetryAfter([first], now), 120)
  assert.equal(quotaRetryAfter([first, second], now), 90)
  const unknown = evaluateGeminiQuota(
    account(window('gemini-5h'), { id: 'gemini-weekly', remaining_fraction: 0 }),
    gemini,
    now,
  )
  assert.equal(unknown.resetAt, null)
  assert.equal(quotaRetryAfter([unknown, second], now), 90)
})

test('summarizeGeminiQuota deduplicates tiered variants by canonical base model', () => {
  const reset = new Date(now + 120_000).toISOString()
  const tieredAccount = {
    state: 'ok',
    checked_at: new Date(now).toISOString(),
    models: [
      'gemini-4-neon-low',
      'gemini-4-neon-medium',
      'gemini-4-neon-high',
      'gemini-4-neon-xhigh',
      'gemini-4-argon-low',
      'gemini-4-argon-high',
      'claude-sonnet-4-6-high',
    ],
    quota_groups: [
      {
        windows: [
          { id: 'gemini-5h', remaining_fraction: 0.7, reset_at: reset },
          { id: 'gemini-argon-wtu-5h', remaining_fraction: 0, reset_at: reset },
          { id: '3p-5h', remaining_fraction: 0.9, reset_at: reset },
        ],
      },
    ],
  }
  const summary = summarizeGeminiQuota(tieredAccount, tieredAccount.models, now)
  assert.equal(summary.model_count, 3)
  assert.equal(summary.state, 'partial')
  assert.deepEqual(summary.exhausted_models, ['gemini-4-argon'])

  // Pre-collapsed canonical model names still resolve and deduplicate cleanly.
  const collapsedSummary = summarizeGeminiQuota(
    tieredAccount,
    ['gemini-4-neon', 'gemini-4-argon', 'anti-claude-sonnet-4-6-high', 'gemini-4-argon-high'],
    now,
  )
  assert.equal(collapsedSummary.model_count, 3)
  assert.equal(collapsedSummary.state, 'partial')
  assert.deepEqual(collapsedSummary.exhausted_models, ['gemini-4-argon'])
})

test('summarizeGeminiQuota does not veto fresh available models when another model lacks quotaInfo', () => {
  const reset = new Date(now + 120_000).toISOString()
  const partialUnknownAccount = {
    state: 'ok',
    checked_at: new Date(now).toISOString(),
    models: ['gemini-3-flash', 'gemini-4-neon', 'claude-sonnet-4-6'],
    quotas: [
      { model: 'gemini-3-flash', remaining_fraction: 0.85, reset_at: reset },
      { model: 'gemini-4-neon', remaining_fraction: 0.5, reset_at: reset },
      // claude-sonnet-4-6 intentionally omits quotaInfo
    ],
  }
  const summary = summarizeGeminiQuota(partialUnknownAccount, partialUnknownAccount.models, now)
  assert.equal(summary.snapshot_state, 'fresh')
  assert.equal(summary.state, 'available')
  assert.equal(summary.available_count, 2)
  assert.deepEqual(summary.exhausted_models, [])
  assert.deepEqual(summary.unknown_models, ['anti-claude-sonnet-4-6'])
})

test('summarizeGeminiQuota classifies agy_usage quota_groups accurately with empty quotas and supports staleAfterMs', () => {
  const fiveHourReset = new Date(now + 1_800_000).toISOString()
  const weeklyReset = new Date(now + 6 * 86_400_000).toISOString()
  const agyAccount = {
    state: 'ok',
    usage_source: 'agy_usage',
    usage_probed_at: new Date(now - 90_000).toISOString(),
    checked_at: new Date(now - 90_000).toISOString(),
    data_at: new Date(now - 90_000).toISOString(),
    quotas: [],
    quota_groups: [
      {
        name: 'Gemini Models',
        windows: [
          { id: 'gemini-5h', period: '5h', remaining_fraction: 0.85, reset_at: fiveHourReset },
          { id: 'gemini-weekly', period: 'weekly', remaining_fraction: 0.97, reset_at: weeklyReset },
        ],
      },
    ],
  }

  // With models & empty per-model quotas -> available + window readouts
  const withModels = summarizeGeminiQuota(agyAccount, ['gemini-4-hydrogen', 'gemini-3-flash'], now)
  assert.equal(withModels.snapshot_state, 'fresh')
  assert.equal(withModels.state, 'available')
  assert.equal(withModels.available_count, 2)
  assert.deepEqual(withModels.windows, {
    five_hour: { remaining_fraction: 0.85, reset_at: fiveHourReset },
    weekly: { remaining_fraction: 0.97, reset_at: weeklyReset },
  })

  // With empty enabledModels -> still derives available from agy_usage quota_groups instead of unknown
  const noModels = summarizeGeminiQuota(agyAccount, [], now)
  assert.equal(noModels.snapshot_state, 'fresh')
  assert.equal(noModels.state, 'available')
  assert.equal(noModels.windows?.five_hour?.remaining_fraction, 0.85)

  // Exhausted window in agy_usage -> exhausted + earliest reset_at
  const exhaustedAgy = {
    ...agyAccount,
    quota_groups: [
      {
        name: 'Gemini Models',
        windows: [
          { id: 'gemini-5h', period: '5h', remaining_fraction: 0, reset_at: fiveHourReset },
          { id: 'gemini-weekly', period: 'weekly', remaining_fraction: 0, reset_at: weeklyReset },
        ],
      },
    ],
  }
  assert.equal(summarizeGeminiQuota(exhaustedAgy, ['gemini-4-hydrogen'], now).state, 'exhausted')
  const exhaustedNoModels = summarizeGeminiQuota(exhaustedAgy, [], now)
  assert.equal(exhaustedNoModels.state, 'exhausted')
  assert.equal(exhaustedNoModels.reset_at, fiveHourReset)

  // Custom staleAfterMs honors shorter polling intervals (90s old > 60s threshold -> stale)
  const customStale = summarizeGeminiQuota(agyAccount, ['gemini-4-hydrogen'], now, { staleAfterMs: 60_000 })
  assert.equal(customStale.snapshot_state, 'stale')
  assert.equal(customStale.state, 'unknown')

  // Flat parse_usage_json buckets also work in evaluateGeminiQuota & projectGeminiQuotaAccount
  const flatAccount = {
    state: 'ok',
    usage_source: 'agy_usage',
    usage_probed_at: new Date(now).toISOString(),
    quota_groups: [
      { id: 'gemini-5h', window: '5h', remaining_fraction: 0, reset_at: fiveHourReset },
      { id: 'gemini-weekly', window: 'weekly', remaining_fraction: 0.9, reset_at: weeklyReset },
    ],
  }
  assert.equal(evaluateGeminiQuota(flatAccount, gemini, now).exhausted, true)
  const projected = projectGeminiQuotaAccount(flatAccount)
  assert.equal(projected.quota_groups[0].windows[0].period, '5h')
  assert.equal(summarizeGeminiQuota(flatAccount, ['gemini-4-hydrogen'], now).state, 'exhausted')
})

test('summarizeGeminiQuota ignores expired per-model leftovers once a fresh agy_usage group window covers the model', () => {
  // The /usage probe refreshes quota_groups only; per-model quotas from an earlier model
  // fetch stay behind with a reset time that already passed on an idle account.
  const past = new Date(now - 3_600_000).toISOString()
  const idleAccount = {
    state: 'ok',
    usage_source: 'agy_usage',
    usage_probed_at: new Date(now - 30_000).toISOString(),
    checked_at: new Date(now - 30_000).toISOString(),
    model_catalog: [{ id: 'gemini-4-hydrogen-high', provider: 'google', quota_group: 'gemini' }],
    quotas: [{ model: 'gemini-4-hydrogen-high', remaining_fraction: 1, reset_at: past }],
    quota_groups: [
      {
        name: 'Gemini Models',
        windows: [
          { id: 'gemini-5h', period: '5h', remaining_fraction: 1, reset_at: new Date(now + 18_000_000).toISOString() },
          {
            id: 'gemini-weekly',
            period: 'weekly',
            remaining_fraction: 1,
            reset_at: new Date(now + 6 * 86_400_000).toISOString(),
          },
        ],
      },
    ],
  }
  const summary = summarizeGeminiQuota(idleAccount, ['gemini-4-hydrogen-high'], now)
  assert.equal(summary.snapshot_state, 'fresh')
  assert.equal(summary.state, 'available')
  assert.equal(summary.unknown_count, 0)

  // Unexpired per-model quotas still count, so an exhausted model stays exhausted.
  const future = new Date(now + 600_000).toISOString()
  const drained = {
    ...idleAccount,
    quotas: [{ model: 'gemini-4-hydrogen-high', remaining_fraction: 0, reset_at: future }],
  }
  assert.equal(summarizeGeminiQuota(drained, ['gemini-4-hydrogen-high'], now).state, 'exhausted')

  // Without a covering group window the expired leftover is still unknown.
  const noGroups = { ...idleAccount, quota_groups: [] }
  assert.equal(summarizeGeminiQuota(noGroups, ['gemini-4-hydrogen-high'], now).state, 'unknown')

  // Non-agy snapshots keep the strict rule (expired window = unknown).
  const { usage_source: _ignored, ...plain } = idleAccount
  assert.equal(summarizeGeminiQuota(plain, ['gemini-4-hydrogen-high'], now).unknown_count, 1)
})

test('shared Gemini 5h/7d summaries and scheduler telemetry ignore depleted 3P buckets and preserve zero-epoch resets', () => {
  const gemini5hReset = new Date(now + 5 * 3_600_000).toISOString()
  const geminiWeeklyReset = new Date(now + 5 * 86_400_000).toISOString()
  const thirdPartyWeeklyReset = new Date(now + 3 * 86_400_000).toISOString()
  const g04LikeAccount = {
    state: 'ok',
    usage_source: 'agy_usage',
    usage_probed_at: new Date(now - 30_000).toISOString(),
    checked_at: new Date(now - 30_000).toISOString(),
    data_at: new Date(now - 30_000).toISOString(),
    models: ['gemini-4-hydrogen-high', 'claude-sonnet-4-6-high'],
    quotas: [],
    quota_groups: [
      {
        name: 'Gemini Models',
        windows: [
          { id: 'gemini-5h', period: '5h', remaining_fraction: 1.0, reset_at: gemini5hReset },
          { id: 'gemini-weekly', period: 'weekly', remaining_fraction: 0.592, reset_at: geminiWeeklyReset },
        ],
      },
      {
        name: 'Claude and GPT models',
        windows: [
          { id: '3p-5h', period: '5h', remaining_fraction: 1.0, reset_at: '1970-01-01T00:00:00Z' },
          { id: '3p-weekly', period: 'weekly', remaining_fraction: 0.0, reset_at: thirdPartyWeeklyReset },
        ],
      },
    ],
  }

  // Per-model admission still blocks Claude (3P) while allowing Gemini.
  assert.equal(evaluateGeminiQuota(g04LikeAccount, resolve('gemini-4-hydrogen'), now).exhausted, false)
  assert.equal(evaluateGeminiQuota(g04LikeAccount, resolve('anti-claude-sonnet-4-6-high'), now).exhausted, true)

  // Panel quota_status.windows must reflect Gemini shared windows (not 3p-weekly = 0).
  const summary = summarizeGeminiQuota(g04LikeAccount, ['gemini-4-hydrogen', 'claude-sonnet-4-6'], now)
  assert.equal(summary.state, 'partial')
  assert.deepEqual(summary.windows, {
    five_hour: { remaining_fraction: 1.0, reset_at: gemini5hReset },
    weekly: { remaining_fraction: 0.592, reset_at: geminiWeeklyReset },
  })

  // Scheduler telemetry must report separate shared Gemini 5h/7d utilization (0% / 41%), never 100% from 3p-weekly.
  assert.deepEqual(geminiSharedQuotaUtilPcts(g04LikeAccount, now), { u5: 0, u7: 41 })

  // Protobuf zero-epoch reset_at on an untouched window is treated as open (not expired).
  const untouched = {
    quota_groups: [
      {
        name: 'Gemini Models',
        windows: [
          { id: 'gemini-5h', period: '5h', remaining_fraction: 1.0, reset_at: '1970-01-01T00:00:00Z' },
          { id: 'gemini-weekly', period: 'weekly', remaining_fraction: 0.8, reset_at: geminiWeeklyReset },
        ],
      },
    ],
  }
  assert.deepEqual(geminiSharedWindowQuotas(untouched, now), {
    five_hour: { remaining_fraction: 1.0, reset_at: null },
    weekly: { remaining_fraction: 0.8, reset_at: geminiWeeklyReset },
  })
  assert.deepEqual(geminiSharedQuotaUtilPcts(untouched, now), { u5: 0, u7: 20 })
})
