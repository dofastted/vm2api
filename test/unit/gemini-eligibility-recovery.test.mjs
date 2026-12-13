import assert from 'node:assert/strict'
import test from 'node:test'
import { checkGeminiAccounts } from '../../src/lib/gemini/routes.mjs'
import { createGeminiSlotPrefs } from '../../src/lib/gemini/slot-prefs.mjs'

test('Gemini eligibility recovery requires a fresh, clean full account check, not a cached or partial 200', async () => {
  const now = Date.parse('2026-11-26T12:00:00Z')
  const env = {
    id: 'env-recheck',
    proxy_id: 'px-1',
    auth_method: 'oauth',
    auth_state: 'authorized',
    account: { state: 'ok', checked_at: '2026-11-26T10:00:00Z' },
  }
  const slotPrefs = createGeminiSlotPrefs({ now: () => now })
  const observations = []
  const prior = { state: 'partial', eligibility: 'ineligible', error_code: 'gemini_account_ineligible' }
  const good = { state: 'ok', checked_at: new Date(now).toISOString(), plan_id: 'current', tos_accepted: true }
  const check = async (account) => {
    const report = await checkGeminiAccounts({
      now: () => now,
      force: true,
      slotPrefs,
      proxyPool: {
        snapshot: () => ({ proxies: [{ id: env.proxy_id, enabled: true, status: 'ok' }] }),
        getProxyByIdWithAuth: (id) => ({ id, url: 'socks5h://192.0.2.1:1080' }),
      },
      getSchedulerRuntime: () => ({ observeCredentialHealth: async (o) => observations.push(o) }),
      callHost: async (op) =>
        op === 'list' ? { payload_state: 'installed', environments: [env] } : { ...env, account },
    })
    assert.equal(report.checked, 1)
    return observations.pop()
  }
  assert.equal((await check(prior)).error_code, 'gemini_account_ineligible')
  assert.equal(slotPrefs.resolved(env.id).unschedulable.reason, 'ineligible')
  for (const patch of [
    { state: 'partial' },
    { checked_at: env.account.checked_at },
    { data_at: env.account.checked_at },
    { eligibility: 'location_unsupported' },
    { error_code: 'gemini_proxy_error' },
    { upstream_reason: 'TOS_VIOLATION' },
    { validation_url: 'pending' },
    { http_status: 403 },
    { tos_accepted: false },
    { plan_id: null },
    { plan_id: '  ' },
  ]) {
    assert.notEqual((await check({ ...good, ...patch }))?.eligibility, 'eligible')
  }
  // The preference may already have recovered, including after a restart.
  assert.equal(slotPrefs.resolved(env.id).unschedulable, null)
  assert.deepEqual(await check(good), {
    node_key: `gemini_env:${env.id}`,
    source: 'kernel_health',
    http_status: 200,
    eligibility: 'eligible',
    observed_at_ms: now,
  })
  slotPrefs.patch(env.id, { schedulable: false })
  assert.notEqual((await check(good))?.eligibility, 'eligible')
})
