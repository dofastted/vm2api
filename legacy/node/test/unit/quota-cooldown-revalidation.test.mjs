import { test } from 'node:test'
import assert from 'node:assert/strict'
import {
  DEFAULT_QUOTA_COOLDOWN_REVALIDATION,
  createCodexQuotaCooldownRevalidation,
  createQuotaCooldownRevalidationMonitor,
  evaluateQuotaCooldownSample,
  extractQuotaSample,
  normalizeQuotaCooldownRevalidationConfig,
} from '../../src/lib/scheduler/quota-cooldown-revalidation.mjs'

const NOW = Date.parse('2026-12-13T04:00:00.000Z')
const DAY_MS = 24 * 3600_000
const HOUR_MS = 3600_000

/** A penalty the runtime already filtered to "active, node-level, not permanent". */
function penalty(overrides = {}) {
  return {
    until: NOW + 3 * DAY_MS,
    reason: 'quota_exhausted',
    ladder_step: 0,
    node_type: 'codex_vm',
    ...overrides,
  }
}

/** A `queryOpenaiQuota` success payload: `usage.snapshot` + `quota` statuses. */
function probeResult({ primary = 12, secondary = 0, at = NOW, status5h = 'ok', status7d = 'ok' } = {}) {
  return {
    ok: true,
    usage: {
      snapshot: {
        primary_used_percent: primary,
        secondary_used_percent: secondary,
        updated_at: new Date(at).toISOString(),
      },
      quota: { status_5h: status5h, status_7d: status7d },
    },
    quota: { status_5h: status5h, status_7d: status7d },
    fetched_at: new Date(at).toISOString(),
  }
}

/**
 * Monitor whose penalties were already first seen `ageMs` ago, so the min-age
 * gate does not hide the behaviour under test.
 */
function monitorWith({ penalties, probeOne, unrest, config, ageMs = 2 * HOUR_MS, now = NOW } = {}) {
  const clock = { now: now - ageMs }
  const logs = []
  const unrestCalls = []
  const probed = []
  const mon = createQuotaCooldownRevalidationMonitor({
    config,
    now: () => clock.now,
    listPenalties: () => penalties,
    probeOne: async (vmId) => {
      probed.push(vmId)
      return probeOne ? probeOne(vmId) : probeResult()
    },
    unrest: async (nodeKey, vmId) => {
      unrestCalls.push(nodeKey)
      return unrest ? unrest(nodeKey, vmId) : { ok: true }
    },
    nodeKey: (vmId) => `codex_vm:${vmId}`,
    logger: { info: (line) => logs.push(line), warn: (line) => logs.push(line) },
  })
  // First tick only records first-seen; advance the clock so penalties age.
  return {
    mon,
    logs,
    unrestCalls,
    probed,
    clock,
    advance: async (ms) => {
      clock.now += ms
      return mon.runOnce()
    },
  }
}

test('normalize fills defaults and clamps', () => {
  const d = normalizeQuotaCooldownRevalidationConfig()
  assert.deepEqual(d, { ...DEFAULT_QUOTA_COOLDOWN_REVALIDATION })
  assert.equal(d.enabled, true)
  assert.equal(d.interval_secs, 600)
  assert.equal(d.min_penalty_age_secs, 1800)
  assert.equal(d.min_remaining_secs, 900)
  assert.equal(d.recheck_backoff_secs, 1800)
  assert.equal(d.max_per_tick, 3)
  assert.equal(d.concurrency, 1)

  const clamped = normalizeQuotaCooldownRevalidationConfig({
    enabled: 'false',
    interval_secs: 5,
    min_penalty_age_secs: -1,
    min_remaining_secs: 999_999,
    max_per_tick: 500,
  })
  assert.equal(clamped.enabled, false)
  assert.equal(clamped.interval_secs, 60)
  assert.equal(clamped.min_penalty_age_secs, 0)
  assert.equal(clamped.min_remaining_secs, 86_400)
  assert.equal(clamped.max_per_tick, 50)

  const junk = normalizeQuotaCooldownRevalidationConfig({ interval_secs: 'abc', max_per_tick: null })
  assert.equal(junk.interval_secs, 600)
  assert.equal(junk.max_per_tick, 3)
  assert.equal(normalizeQuotaCooldownRevalidationConfig(null).enabled, true)
})

test('clears a quota penalty when both windows recovered and the sample is fresh', async () => {
  const { mon, unrestCalls, probed, advance, logs } = monitorWith({
    penalties: new Map([['vm-45', penalty()]]),
  })
  await mon.runOnce() // first seen
  const run = await advance(2 * HOUR_MS)
  assert.deepEqual(probed, ['vm-45'])
  assert.deepEqual(unrestCalls, ['codex_vm:vm-45'])
  assert.equal(run.cleared, 1)
  assert.deepEqual(run.items, [
    { node_key: 'codex_vm:vm-45', vm_id: 'vm-45', action: 'cleared', reason: 'windows_recovered' },
  ])
  assert.ok(logs.some((line) => line.includes('"action":"cleared"') && line.includes('windows_recovered')))
})

test('leaves the penalty when a window is still at 100%', async () => {
  for (const full of [{ primary: 100 }, { secondary: 100 }]) {
    const { mon, unrestCalls, advance } = monitorWith({
      penalties: new Map([['vm-45', penalty()]]),
      probeOne: () => probeResult(full),
    })
    await mon.runOnce()
    const run = await advance(2 * HOUR_MS)
    assert.deepEqual(unrestCalls, [])
    assert.equal(run.cleared, 0)
    assert.equal(run.items.at(-1).reason, 'window_full')
  }
})

test('leaves the penalty when the probe fails or throws', async () => {
  const failing = [
    () => ({ ok: false, error: 'upstream_auth', status: 401 }),
    () => null,
    () => {
      throw new Error('socket hang up')
    },
    async () => {
      throw new Error('rejected')
    },
  ]
  for (const probeOne of failing) {
    const { mon, unrestCalls, advance } = monitorWith({
      penalties: new Map([['vm-45', penalty()]]),
      probeOne,
    })
    await mon.runOnce()
    const run = await advance(2 * HOUR_MS)
    assert.deepEqual(unrestCalls, [])
    assert.equal(run.cleared, 0)
    assert.equal(run.items.at(-1).action, 'skipped')
  }
})

test('leaves the penalty when the sample is not newer than the penalty', async () => {
  // Sample stamped before the penalty was first seen: never act on it.
  const { mon, unrestCalls, advance } = monitorWith({
    penalties: new Map([['vm-45', penalty()]]),
    probeOne: () => probeResult({ at: NOW - 3 * HOUR_MS - 60_000 }),
  })
  await mon.runOnce()
  const run = await advance(2 * HOUR_MS)
  assert.deepEqual(unrestCalls, [])
  assert.equal(run.items.at(-1).reason, 'sample_stale')
})

test('never touches other reasons, permanent bans, or non-Codex nodes', async () => {
  const penalties = new Map([
    ['vm-45', penalty({ reason: 'provider_overloaded' })],
    ['vm-46', penalty({ reason: 'quota_exhausted', permanent: true })],
    ['vm-47', penalty({ reason: 'quota_exhausted', until: 8e15 })],
    ['vm-48', penalty({ node_type: 'claude_vm' })],
    ['env-9', penalty({ node_type: 'gemini_env' })],
  ])
  const { mon, unrestCalls, probed, advance } = monitorWith({ penalties })
  await mon.runOnce()
  const run = await advance(2 * HOUR_MS)
  assert.deepEqual(probed, [])
  assert.deepEqual(unrestCalls, [])
  assert.equal(run.quota_penalties, 0)
  assert.equal(run.candidates, 0)
})

test('respects min penalty age and min remaining time', async () => {
  const young = monitorWith({ penalties: new Map([['vm-45', penalty()]]), ageMs: 0 })
  await young.mon.runOnce()
  const youngRun = await young.advance(60_000)
  assert.deepEqual(young.probed, [])
  assert.equal(youngRun.items.at(-1).reason, 'penalty_too_young')

  const soon = monitorWith({ penalties: new Map([['vm-45', penalty({ until: NOW + 5 * 60_000 })]]) })
  await soon.mon.runOnce()
  const soonRun = await soon.advance(2 * HOUR_MS)
  assert.deepEqual(soon.probed, [])
  assert.deepEqual(soon.unrestCalls, [])
  assert.equal(soonRun.items.at(-1).reason, 'expiring_soon')
})

test('a penalty whose cooldown_until changed is treated as new (age restarts)', async () => {
  const penalties = new Map([['vm-45', penalty()]])
  const { mon, unrestCalls, probed, advance, clock } = monitorWith({
    penalties,
    ageMs: 0,
    probeOne: () => probeResult({ at: clock.now }),
  })
  await mon.runOnce() // first seen at T0
  // The scheduler re-issues the cooldown with a later reset: a new penalty, so
  // its age restarts even though 40 min (> the 30 min default) passed since T0.
  penalties.set('vm-45', penalty({ until: NOW + 4 * DAY_MS }))
  const run = await advance(40 * 60_000)
  assert.equal(run.items.at(-1).reason, 'penalty_too_young')
  assert.deepEqual(probed, [])
  assert.deepEqual(unrestCalls, [])
  // ...and it becomes eligible again once the new penalty itself ages past the gate.
  const later = await advance(40 * 60_000)
  assert.deepEqual(probed, ['vm-45'])
  assert.equal(later.cleared, 1)
})

test('disabled config does nothing at all', async () => {
  const { mon, unrestCalls, probed, advance } = monitorWith({
    penalties: new Map([['vm-45', penalty()]]),
    config: { enabled: false },
  })
  await mon.runOnce()
  const run = await advance(2 * HOUR_MS)
  assert.deepEqual(probed, [])
  assert.deepEqual(unrestCalls, [])
  assert.equal(run.skipped, 'disabled')
  assert.equal(mon.start().started, false)
})

test('max_per_tick bounds the probes per tick and rotates between slots', async () => {
  const penalties = new Map([
    ['vm-45', penalty()],
    ['vm-46', penalty()],
    ['vm-47', penalty()],
    ['vm-48', penalty()],
  ])
  const { mon, probed, advance } = monitorWith({ penalties, config: { max_per_tick: 2 } })
  await mon.runOnce()
  const first = await advance(2 * HOUR_MS)
  assert.equal(first.probed, 2)
  assert.equal(probed.length, 2)
  const second = await advance(2 * HOUR_MS)
  assert.equal(second.probed, 2)
  // Rotation: the slots probed first tick are tried last on the next one.
  assert.notDeepEqual(probed.slice(2, 4), probed.slice(0, 2))
  assert.equal(new Set(probed).size, 4)
})

test('an unrest failure is reported and never throws out of the tick', async () => {
  const { mon, unrestCalls, advance } = monitorWith({
    penalties: new Map([['vm-45', penalty()]]),
    unrest: () => {
      throw new Error('kernel unreachable')
    },
  })
  await mon.runOnce()
  const run = await advance(2 * HOUR_MS)
  assert.deepEqual(unrestCalls, ['codex_vm:vm-45'])
  assert.equal(run.cleared, 0)
  assert.equal(run.items.at(-1).reason, 'unrest_failed')
})

test('a broken penalty source never breaks the tick', async () => {
  const mon = createQuotaCooldownRevalidationMonitor({
    now: () => NOW,
    listPenalties: () => {
      throw new Error('pg down')
    },
    probeOne: () => assert.fail('must not probe'),
    unrest: () => assert.fail('must not unrest'),
  })
  const run = await mon.runOnce()
  assert.equal(run.error, 'pg down')
  assert.equal(run.cleared, 0)
})

test('array-shaped penalty rows are accepted too', async () => {
  const { mon, unrestCalls, advance } = monitorWith({
    penalties: [
      {
        node_key: 'codex_vm:vm-45',
        node_type: 'codex_vm',
        node_cooldown_until_ms: NOW + 3 * DAY_MS,
        node_cooldown_reason: 'quota_exhausted',
      },
    ],
  })
  await mon.runOnce()
  const run = await advance(2 * HOUR_MS)
  assert.deepEqual(unrestCalls, ['codex_vm:vm-45'])
  assert.equal(run.cleared, 1)
})

test('decision rule in isolation', () => {
  const base = { updatedAtMs: NOW, penaltySinceMs: NOW - HOUR_MS }
  assert.deepEqual(
    evaluateQuotaCooldownSample({ ...base, snapshot: { primary_used_percent: 0, secondary_used_percent: 99 } }),
    {
      clear: true,
      reason: 'windows_recovered',
    },
  )
  assert.equal(
    evaluateQuotaCooldownSample({ ...base, snapshot: { primary_used_percent: 100, secondary_used_percent: 0 } }).reason,
    'window_full',
  )
  assert.equal(evaluateQuotaCooldownSample({ ...base, snapshot: { primary_used_percent: 0 } }).reason, 'window_missing')
  assert.equal(evaluateQuotaCooldownSample({ ...base, snapshot: null }).reason, 'sample_missing')
  assert.equal(
    evaluateQuotaCooldownSample({
      ...base,
      snapshot: { primary_used_percent: 1, secondary_used_percent: 1 },
      updatedAtMs: null,
    }).reason,
    'sample_time_missing',
  )
  assert.equal(
    evaluateQuotaCooldownSample({
      ...base,
      snapshot: { primary_used_percent: 1, secondary_used_percent: 1 },
      updatedAtMs: NOW - HOUR_MS,
    }).reason,
    'sample_stale',
  )
  assert.equal(
    evaluateQuotaCooldownSample({
      ...base,
      snapshot: { primary_used_percent: 1, secondary_used_percent: 1 },
      quota: { status_5h: 'ok', status_7d: 'limited' },
    }).reason,
    'window_limited',
  )
})

test('extractQuotaSample reads the queryOpenaiQuota payload and its failures', () => {
  assert.equal(extractQuotaSample(probeResult()).ok, true)
  assert.equal(extractQuotaSample(probeResult()).updatedAtMs, NOW)
  assert.equal(extractQuotaSample({ ok: false, error: 'oauth_revoked' }).reason, 'oauth_revoked')
  assert.equal(extractQuotaSample(undefined).reason, 'probe_failed')
  const wrapped = extractQuotaSample({
    ok: true,
    data: { usage: { snapshot: { updated_at: new Date(NOW).toISOString() } }, probed_at: new Date(NOW).toISOString() },
  })
  assert.equal(wrapped.updatedAtMs, NOW)
})

test('a window that is still full is not asked again until the backoff has passed', async () => {
  const penalties = new Map([['vm-45', penalty()]])
  const { mon, probed, unrestCalls, advance } = monitorWith({
    penalties,
    ageMs: 0,
    // Sample stamped just after first-seen, so it reads as fresh and the answer is "full"
    probeOne: () => probeResult({ secondary: 100, at: NOW + 1 }),
  })
  await mon.runOnce() // first seen
  await advance(31 * 60_000) // past the min-age gate: first probe, window still full
  assert.deepEqual(probed, ['vm-45'])
  await advance(10 * 60_000) // next tick: backed off
  await advance(10 * 60_000)
  assert.deepEqual(probed, ['vm-45'])
  assert.deepEqual(unrestCalls, [])
  await advance(11 * 60_000) // 31 min after the probe: asked again
  assert.deepEqual(probed, ['vm-45', 'vm-45'])
})

test('a new penalty (different until) clears backoff from the earlier one', async () => {
  const penalties = new Map([['vm-45', penalty({ until: NOW + 48 * HOUR_MS })]])
  let t = NOW
  let sample = () => probeResult({ secondary: 100, at: t + 1 })
  const probed = []
  const unrestCalls = []
  const mon = createQuotaCooldownRevalidationMonitor({
    config: { min_penalty_age_secs: 600, recheck_backoff_secs: 7200 },
    listPenalties: () => penalties,
    probeOne: async (vmId) => {
      probed.push(vmId)
      return sample()
    },
    unrest: async (nodeKey) => unrestCalls.push(nodeKey),
    now: () => t,
    logger: { info() {}, warn() {} },
  })
  await mon.runOnce() // first seen for penalty #1
  t += 11 * 60_000
  await mon.runOnce() // probed & backed off for 2h
  assert.deepEqual(probed, ['vm-45'])

  // Penalty replaced with a brand-new `until` while the 2h backoff would still be active.
  penalties.set('vm-45', penalty({ until: NOW + 72 * HOUR_MS }))
  sample = () => probeResult({ primary: 0, secondary: 0, at: t + 1 })
  t += 10 * 60_000
  await mon.runOnce() // first seen for penalty #2 (min_age resets)
  assert.deepEqual(probed, ['vm-45'])
  t += 11 * 60_000 // well inside old 2h backoff, past new 10m min_age
  await mon.runOnce()
  assert.deepEqual(probed, ['vm-45', 'vm-45'])
  assert.deepEqual(unrestCalls, ['codex_vm:vm-45'])
})

/**
 * The server wiring over fakes: penalties come from a fake `SchedulerRuntime`, the
 * first tick only records first-seen, so `run()` twice before asserting on probes.
 */
function wired({ penalties, probe, unrest, withoutRuntime = false } = {}) {
  const clock = { now: NOW - 2 * HOUR_MS }
  const counts = { unrest: 0, probe: 0 }
  const probeArgs = []
  const recorded = []
  const rt = {
    activeNodePenalties: (nowMs, opts) => {
      assert.equal(nowMs, clock.now)
      assert.deepEqual(opts.nodeTypes, ['codex_vm'])
      return penalties
    },
    unrestNode: async (nodeKey) => {
      counts.unrest += 1
      counts.lastNodeKey = nodeKey
      return unrest ? unrest(nodeKey) : { unrested: true }
    },
  }
  const mon = createCodexQuotaCooldownRevalidation({
    ...(withoutRuntime ? {} : { getSchedulerRuntime: () => rt }),
    accountQuota: { recordLastProbe: (id, rec) => recorded.push([id, rec]) },
    probeOne: async (vmId) => {
      counts.probe += 1
      probeArgs.push(vmId)
      return probe ? probe() : probeResult({ at: clock.now })
    },
    now: () => clock.now,
    logger: { info() {}, warn() {} },
  })
  return {
    mon,
    counts,
    probeArgs,
    recorded,
    penalties,
    // One tick; the clock moves to NOW afterwards so the next tick is past the min-age gate.
    run: async () => {
      const run = mon.runOnce()
      clock.now = NOW
      return run
    },
  }
}

test('server wiring: probes the slot, records the probe, and clears through the runtime', async () => {
  const penalties = new Map([['vm-45', penalty({ until: NOW + 2 * HOUR_MS })]])
  const w = wired({ penalties, unrest: () => (penalties.delete('vm-45'), { unrested: true, db_cleared: 1 }) })
  assert.equal(w.mon.getConfig().enabled, true)
  await w.run() // first seen
  const run = await w.run()

  assert.equal(w.counts.probe, 1)
  assert.deepEqual(w.probeArgs, ['vm-45'])

  assert.equal(w.recorded.length, 1)
  assert.equal(w.recorded[0][0], 'vm-45')
  assert.equal(w.recorded[0][1].ok, true)
  assert.equal(w.recorded[0][1].source, 'vm-oauth-usage')

  assert.equal(w.counts.unrest, 1)
  assert.equal(w.counts.lastNodeKey, 'codex_vm:vm-45')
  assert.equal(run.cleared, 1)
})

test('server wiring: a failed probe is recorded as such on the account row', async () => {
  const w = wired({
    penalties: new Map([['vm-45', penalty()]]),
    probe: () => ({ ok: false, error: 'oauth_revoked', status: 502, message: 'GPT OAuth 凭证已被吊销' }),
  })
  await w.run()
  await w.run()
  assert.equal(w.counts.unrest, 0)
  assert.equal(w.recorded[0][1].ok, false)
  assert.equal(w.recorded[0][1].error, 'GPT OAuth 凭证已被吊销')
  assert.equal(w.recorded[0][1].status, 502)
})

test('server wiring: a clear the scheduler rejected is reported, not counted as cleared', async () => {
  // unrestNode answers a rejected clear in its result instead of throwing
  const w = wired({ penalties: new Map([['vm-45', penalty()]]), unrest: () => ({ unrested: false }) })
  await w.run()
  const run = await w.run()
  assert.equal(w.counts.unrest, 1)
  assert.equal(run.cleared, 0)
  assert.equal(run.items.at(-1).reason, 'unrest_failed')
  assert.equal(w.penalties.size, 1)
})

test('server wiring: never clears a penalty that changed while the probe was in flight', async () => {
  const changes = [
    (penalties) => penalties.delete('vm-45'), // expired, or cleared by an operator
    (penalties) => penalties.set('vm-45', penalty({ reason: 'permanent_ban' })), // became something else
    (penalties) => penalties.set('vm-45', penalty({ until: NOW + 4 * DAY_MS })), // replaced by a newer quota penalty
  ]
  for (const change of changes) {
    const penalties = new Map([['vm-45', penalty()]])
    const w = wired({ penalties, probe: () => (change(penalties), probeResult({ at: NOW })) })
    await w.run()
    const run = await w.run()
    assert.equal(w.counts.probe, 1)
    assert.equal(w.counts.unrest, 0, 'unrestNode must not be called')
    assert.equal(run.cleared, 0)
    assert.equal(run.items.at(-1).reason, 'unrest_failed')
  }
})

test('server wiring: no scheduler runtime means no work and no throw', async () => {
  const w = wired({ penalties: new Map([['vm-45', penalty()]]), withoutRuntime: true })
  await w.run()
  const run = await w.run()
  assert.equal(run.penalties, 0)
  assert.equal(run.candidates, 0)
  assert.equal(w.counts.probe, 0)
})
