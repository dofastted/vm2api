import assert from 'node:assert/strict'
import { test } from 'node:test'
import { createNotifyMonitor, summarizePoolAvailability } from '../../src/lib/admin/notify.mjs'
import { collectOperationalSnapshot, detectOperationalSignals } from '../../src/lib/admin/notify/snapshot.mjs'

const now = Date.parse('2026-12-07T04:00:00Z')

function poolSnapshot(vms) {
  const summary = summarizePoolAvailability(vms, now)
  // snapshotAccountPool attaches enriched VM records for internal aggregation only.
  Object.defineProperty(summary, 'raw_vms', { value: vms, enumerable: false, configurable: true })
  return summary
}

function assertPrivateRecordsHidden(snapshot) {
  assert.equal(Object.keys(snapshot).includes('raw_vms'), false)
  assert.equal(JSON.stringify(snapshot).includes('internal-fixture-marker'), false)
}

test('notification checks and repeated report previews retain platform and availability from enriched VMs', async (t) => {
  const vms = [
    { id: 'claude-ready', platform: 'anthropic', has_token: true, availability: { key: 'ok', usable: true } },
    { id: 'codex-ready', platform: 'openai', has_token: true, availability: { key: 'ok', usable: true } },
    { id: 'codex-quota', kind: 'codex', has_token: true, availability: { key: 'quota', usable: true, accept: false } },
    { id: 'codex-invalid', platform: 'openai', has_token: true, availability: { key: 'bad', usable: false } },
    { id: 'codex-empty', platform: 'openai', has_token: false },
  ]
  for (const vm of vms) vm.internal_fixture = 'internal-fixture-marker'
  const base = poolSnapshot(vms)
  const collected = []
  const monitor = createNotifyMonitor({
    now: () => now,
    snapshot: () => base,
    vmSnapshot: () => [{ id: 'claude-ready', online: true }],
    operationalSnapshot: async (options) => {
      const result = await collectOperationalSnapshot({
        ...options,
        now,
        geminiScheduler: { listEnvironments: () => [{ id: 'gemini-ready', auth_state: 'authorized' }] },
      })
      collected.push(result)
      return result
    },
  })
  t.after(() => monitor.stop())

  await monitor.preview('daily')
  const check = await monitor.runOnce({ send: false })
  await monitor.preview('daily')
  await monitor.preview('weekly')
  await monitor.preview('monthly')
  await monitor.runOnce({ send: false })

  assert.equal(collected.length, 6)
  for (const snapshot of collected) {
    assert.equal(snapshot.platforms.anthropic.total, 1)
    assert.equal(snapshot.platforms.anthropic.valid, 1)
    assert.equal(snapshot.platforms.openai.total, 4)
    assert.equal(snapshot.platforms.openai.valid, 1)
    assert.equal(snapshot.platforms.openai.limited, 1)
    assert.equal(snapshot.platforms.openai.invalid, 2)
    assert.equal(snapshot.platforms.openai.no_token, 1)
    assert.equal(snapshot.platforms.google.valid, 1)
    assertPrivateRecordsHidden(snapshot)
  }
  assertPrivateRecordsHidden(monitor.getStatus())
  assert.equal(check.snapshot.vms.length, 1)
  assert.equal(base.vms, undefined, 'monitor enrichment must not mutate the source snapshot')
})

test('an all-invalid OpenAI pool still produces its platform empty signal after notification collection', async (t) => {
  const base = poolSnapshot([
    { id: 'codex-invalid', platform: 'openai', has_token: true, availability: { key: 'bad', usable: false } },
  ])
  const monitor = createNotifyMonitor({
    snapshot: () => base,
    operationalSnapshot: (options) => collectOperationalSnapshot({ ...options, now }),
  })
  t.after(() => monitor.stop())
  const { snapshot } = await monitor.runOnce({ send: false })
  const signals = detectOperationalSignals(snapshot, {}, now)
  assert.ok(signals.some((signal) => signal.fingerprint === 'pool_empty:openai'))
  assert.equal(snapshot.platforms.anthropic.total, 0)
  assert.equal(snapshot.platforms.openai.invalid, 1)
})

test('OpenAI codex_vm accounts remain detected as openai even without raw_vms fallback', async () => {
  const base = summarizePoolAvailability(
    [
      {
        id: 'slot-x',
        node_type: 'codex_vm',
        chatgpt_plan_type: 'plus',
        has_token: true,
        availability: { key: 'bad', usable: false, reason: 'invalid_grant', probed_at: '2026-12-07T03:00:00Z' },
      },
      {
        id: 'slot-y',
        codex: {},
        plan_type: 'team',
        has_token: true,
        availability: { key: 'ok', usable: true },
      },
    ],
    now,
  )
  // Intentionally omit raw_vms to verify classifyAccount preserves platform & plan.
  const collected = await collectOperationalSnapshot({ baseSnapshot: base, now })
  assert.equal(collected.platforms.anthropic.total, 0)
  assert.equal(collected.platforms.openai.total, 2)
  assert.equal(collected.platforms.openai.valid, 1)
  assert.equal(collected.platforms.openai.invalid, 1)
  assert.equal(collected.issue_accounts[0].platform, 'openai')
  assert.equal(collected.issue_accounts[0].plan, 'Plus')
})
