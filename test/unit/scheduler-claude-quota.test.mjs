import assert from 'node:assert/strict'
import test from 'node:test'
import { createDatabase } from '../../src/lib/db/database.mjs'
import { AccountQuota } from '../../src/lib/pool/account-quota.mjs'
import { createSchedulerRuntime } from '../../src/lib/scheduler/scheduler-runtime.mjs'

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
  return { account, vm, routing, telemetry: () => runtime.buildTelemetryBatch({ now: NOW })[0] }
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

test('Claude quota admission honors each global switch and VM override', () => {
  const { account, vm, routing, telemetry } = fixture()
  account.unified.headers = { '5h': reading(0.97), '7d': reading(0.95) }
  assert.equal(telemetry().schedulable, true)
  vm.policy.quota = { block_on_5h: true, limit_5h: 0.9 }
  assert.equal(telemetry().unschedulable_reason, 'quota_5h_safety')
  routing.quota.block_on_5h = true
  vm.policy.quota = { block_on_5h: false }
  assert.equal(telemetry().schedulable, true)
  vm.policy.quota = { block_on_5h: false, block_on_7d: true, limit_7d: 0.9 }
  assert.equal(telemetry().unschedulable_reason, 'quota_7d_safety')
})

// #2790: the panel shows a missing block_on_* key as on (`!== false`); admission must agree,
// or an older routing.json with a quota section but no block_on keys silently disables the gate.
test('Claude quota admission treats missing block_on_5h/7d keys as on, matching the panel', (t) => {
  const db = createDatabase({ dbPath: ':memory:' })
  t.after(() => db.close())
  const { account, routing, telemetry } = fixture()
  delete routing.quota.block_on_5h
  delete routing.quota.block_on_7d
  account.unified.headers = { '5h': reading(0.97), '7d': reading(0.2) }
  assert.equal(telemetry().unschedulable_reason, 'quota_5h_safety')
  const quota = new AccountQuota({ db, config: routing })
  const verdict = quota.canAccept(account.account_id, { account: structuredClone(account), tier: 'pro', now: NOW })
  assert.equal(verdict.ok, false)
  assert.equal(verdict.reason, 'quota_5h_safety')
  account.unified.headers = { '5h': reading(0.2), '7d': reading(0.99) }
  assert.equal(telemetry().unschedulable_reason, 'quota_7d_safety')
  routing.quota.block_on_5h = false
  routing.quota.block_on_7d = false
  assert.equal(telemetry().schedulable, true, 'an explicit false still turns the gate off')
})

test('Claude quota admission retains tier limits, configured overshoot and upstream rejection gates', () => {
  const { account, routing, telemetry } = fixture({ quota: { block_on_5h: true } })
  account.unified.headers = { '5h': reading(0.88), '7d': reading(0.2) }
  assert.equal(telemetry().schedulable, true, 'Pro 85% + default 5% overshoot still admits 88%')
  account.unified.headers['5h'] = reading(0.9)
  assert.equal(telemetry().unschedulable_reason, 'quota_5h_safety')
  routing.quota.gate_overshoot = 0
  account.unified.headers['5h'] = reading(0.85)
  assert.equal(telemetry().unschedulable_reason, 'quota_5h_safety')
  account.unified.headers['5h'] = reading(null, RESET, 'rejected')
  assert.equal(telemetry().unschedulable_reason, 'quota_5h_cli')
  account.unified.headers['5h'].reset = new Date(NOW - 1).toISOString()
  assert.equal(telemetry().schedulable, true)
})

test('Claude quota admission reads listVms quota_override summaries used by the production runtime', () => {
  const { account, vm, telemetry } = fixture()
  account.unified.headers = { '5h': reading(0.7) }
  delete vm.policy
  vm.quota_override = { block_on_5h: true, limit_5h: 0.6 }
  assert.equal(telemetry().unschedulable_reason, 'quota_5h_safety')
  vm.quota_override = { block_on_5h: false }
  assert.equal(telemetry().schedulable, true)
})

test('Claude telemetry decisions match read-only AccountQuota admission across existing policy combinations', (t) => {
  const db = createDatabase({ dbPath: ':memory:' })
  t.after(() => db.close())
  for (const tier of ['pro', 'max']) {
    for (const enabled of [false, true, undefined]) {
      for (const utilization of [0, 0.65, 0.88, 0.9, 0.97, 1]) {
        for (const override of [null, { limit_5h: 0.6, block_on_5h: !enabled }]) {
          const { account, vm, routing, telemetry } = fixture({
            tier,
            quota: enabled === undefined ? {} : { block_on_5h: enabled, block_on_7d: enabled },
            override,
          })
          account.unified.headers = { '5h': reading(utilization), '7d': reading(0.2) }
          const quota = new AccountQuota({ db, config: routing })
          quota.loadVmQuotaOverrides([{ id: vm.id, quota_override: override }])
          const verdict = quota.canAccept(account.account_id, { account: structuredClone(account), tier, now: NOW })
          const update = telemetry()
          assert.equal(update.schedulable, verdict.ok, JSON.stringify({ tier, enabled, utilization, override }))
          assert.equal(update.unschedulable_reason, verdict.ok ? null : verdict.reason)
        }
      }
    }
  }
})
