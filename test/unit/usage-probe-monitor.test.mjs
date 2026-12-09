import { test } from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { createImportCommit } from '../../src/lib/oauth/import-commit.mjs'
import { writeWorkerCredentialFile } from '../../src/lib/oauth/oauth-credentials.mjs'
import {
  isUsageProbeDue,
  isUsageProbeTarget,
  normalizeUsageProbeConfig,
  createUsageProbeMonitor,
} from '../../src/lib/oauth/usage-probe-monitor.mjs'
import {
  codexUnifiedForUsageProbe,
  buildCodexUsageView,
  extraToCodexSnapshot,
} from '../../src/lib/protocol/codex-usage.mjs'

const live = {
  id: 'vm-13',
  status: 'running',
  has_refresh: true,
  proxy: { host: '127.0.0.1', port: 1080, url: 'socks5h://127.0.0.1:1080' },
}

test('normalize fills usage-probe defaults', () => {
  const n = normalizeUsageProbeConfig({ interval_sec: 3, concurrency: 99, stale_sec: 10 })
  assert.equal(n.enabled, false)
  assert.equal(n.interval_sec, 30)
  assert.equal(n.stale_sec, 60)
  assert.equal(n.concurrency, 8)
  assert.equal(n.run_on_start, true)
})

test('only live credential + proxy slots are usage-probe targets', () => {
  assert.equal(isUsageProbeTarget(live), true)
  assert.equal(isUsageProbeTarget({ ...live, has_refresh: false, has_token: false }), false)
  assert.equal(isUsageProbeTarget({ ...live, status: 'stopped' }), false)
  assert.equal(isUsageProbeTarget({ ...live, proxy: null }), false)
})

test('a never-sampled window hops official /usage once', () => {
  assert.deepEqual(isUsageProbeDue({ unified: { '5h': { utilization: 0, status: 'active' } } }), {
    due: true,
    reason: 'never_sampled_official',
  })
})

test('a live Extra window stays passive', () => {
  const now = Date.parse('2026-09-23T11:25:00.000Z')
  assert.deepEqual(
    isUsageProbeDue(
      {
        unified: {
          headers: {
            '5h': { utilization: 0.2, status: 'allowed', reset: '2026-09-23T16:00:00.000Z' },
          },
        },
      },
      { now },
    ),
    { due: false, reason: 'list_passive_only' },
  )
})

test('an official sample without Extra stays passive', () => {
  const now = Date.parse('2026-09-23T11:25:00.000Z')
  assert.deepEqual(
    isUsageProbeDue(
      {
        unified: {
          source: 'vm-oauth-usage',
          official: {
            '5h': { utilization: 0.22, status: 'allowed', reset: '2026-09-23T16:00:00.000Z' },
          },
        },
      },
      { now },
    ),
    { due: false, reason: 'list_passive_only' },
  )
})

test('a stale Pro classification is rechecked without an elapsed Extra window', () => {
  const now = Date.parse('2026-09-23T11:25:00.000Z')
  const account = {
    unified: {
      account_tier: 'pro',
      fable: { plan_denied: true, status: 403, probed_at: '2026-09-23T10:00:00.000Z' },
      fable_probe_attempted_at: '2026-09-23T10:00:00.000Z',
    },
  }
  assert.deepEqual(isUsageProbeDue(account, { now }), { due: true, reason: 'pro_tier_recheck' })
  account.unified.fable_probe_attempted_at = '2026-09-23T11:20:00.000Z'
  assert.deepEqual(isUsageProbeDue(account, { now }), { due: false, reason: 'probed_recently' })
})

test('an elapsed Extra window is probed once, then held for the gap', () => {
  const now = Date.parse('2026-09-23T11:25:00.000Z')
  const reset = '2026-09-23T01:20:00.000Z'
  const stale = {
    unified: {
      headers: {
        '5h': { utilization: 0, status: 'active', reset, stale_reason: 'reset_elapsed' },
        '7d': { utilization: 0.5, status: 'allowed', reset: '2026-09-24T07:00:00.000Z' },
      },
    },
  }
  assert.deepEqual(isUsageProbeDue(stale, { now }), {
    due: true,
    reason: 'extra_window_elapsed',
  })
  const probed = {
    ...stale,
    unified: {
      ...stale.unified,
      last_probe: { at: '2026-09-23T11:20:00.000Z', ok: true },
    },
  }
  assert.deepEqual(isUsageProbeDue(probed, { now }), {
    due: false,
    reason: 'probed_recently',
  })
})

test('invalid_grant slots are not usage-probe targets', () => {
  assert.equal(
    isUsageProbeTarget({
      ...live,
      refresh_error: 'invalid_grant',
      claude: { refresh_error: 'invalid_grant', has_refresh: true },
    }),
    false,
  )
})

// A live window must reset in the future relative to the monitor's wall clock; a fixed
// date silently turns this fixture into an elapsed window once the date passes.
const liveExtra = {
  headers: {
    '5h': { utilization: 0.2, status: 'allowed', reset: new Date(Date.now() + 3 * 3600_000).toISOString() },
  },
}

test('monitor reconciles Extra and does not call probeAccount', async () => {
  const probed = []
  const reconciled = []
  const monitor = createUsageProbeMonitor({
    config: { interval_sec: 60, stale_sec: 300, run_on_start: false },
    listTargets: () => [live, { ...live, id: 'vm-05' }],
    accountForVm: (vm) => ({ account_id: vm.id, unified: liveExtra }),
    reconcile: (vm) => reconciled.push(vm.id),
    probeOne: async (vm) => {
      probed.push(vm.id)
      return { ok: true, source: 'vm-oauth-usage' }
    },
  })
  const run = await monitor.runOnce()
  assert.deepEqual(reconciled, ['vm-13', 'vm-05'])
  assert.equal(run.due, 0)
  assert.equal(probed.length, 0)
  assert.equal(
    run.items.every((item) => item.reason === 'reconcile_extra'),
    true,
  )
})

test('monitor hops /usage only for an elapsed Extra window', async () => {
  const probed = []
  const staleVm = { ...live, id: 'vm-05' }
  const monitor = createUsageProbeMonitor({
    config: { interval_sec: 60, stale_sec: 300, run_on_start: false },
    listTargets: () => [live, staleVm],
    accountForVm: (vm) =>
      vm.id === 'vm-05'
        ? {
            account_id: vm.id,
            unified: {
              headers: {
                '5h': {
                  utilization: 0,
                  status: 'active',
                  reset: '2026-09-23T01:20:00.000Z',
                  stale_reason: 'reset_elapsed',
                },
              },
            },
          }
        : { account_id: vm.id, unified: liveExtra },
    reconcile: () => {},
    probeOne: async (vm) => {
      probed.push(vm.id)
      return { ok: true, source: 'official-cc-usage' }
    },
  })
  const run = await monitor.runOnce()
  assert.deepEqual(probed, ['vm-05'])
  assert.equal(run.due, 1)
  assert.equal(run.items.find((item) => item.vm_id === 'vm-05')?.reason, 'extra_window_elapsed')
  assert.equal(run.items.find((item) => item.vm_id === 'vm-13')?.reason, 'reconcile_extra')
})

test('#163 A17: an in-use account with a sample older than stale_sec hops even before reset', () => {
  const now = Date.parse('2026-09-23T12:00:00.000Z')
  const account = {
    last_probe: { at: '2026-09-23T10:00:00.000Z', source: 'vm-oauth-usage' },
    unified: {
      source: 'vm-oauth-usage',
      official: { '5h': { utilization: 0.3, status: 'allowed', reset: '2026-09-23T14:00:00.000Z' } },
    },
  }
  const staleMs = 300_000
  assert.deepEqual(isUsageProbeDue(account, { now, staleMs, active: true }), { due: true, reason: 'sample_stale' })
  assert.deepEqual(isUsageProbeDue(account, { now, staleMs, active: false }), {
    due: false,
    reason: 'list_passive_only',
  })
  const edge = { ...account, last_probe: { at: new Date(now - staleMs + 1).toISOString() } }
  assert.notEqual(isUsageProbeDue(edge, { now, staleMs, active: true }).reason, 'sample_stale')
  const expired = { ...account, last_probe: { at: new Date(now - staleMs).toISOString() } }
  assert.equal(isUsageProbeDue(expired, { now, staleMs, active: true }).reason, 'sample_stale')
})

test('#163 A18: timer and a 429 event share one inflight /usage hop per VM', async () => {
  let calls = 0
  let finish
  const monitor = createUsageProbeMonitor({
    config: { concurrency: 1, stale_sec: 60 },
    listTargets: () => [live],
    accountForVm: () => ({ unified: {} }),
    isActive: () => true,
    probeOne: () => {
      calls += 1
      return new Promise((resolve) => {
        finish = resolve
      })
    },
  })
  const timed = monitor.runOnce()
  await new Promise((resolve) => setImmediate(resolve))
  const event = monitor.probeNow('vm-13', 'rate_limited_unknown')
  assert.equal(calls, 1)
  finish({ ok: true, source: 'oauth-usage' })
  const [run, evented] = await Promise.all([timed, event])
  assert.equal(calls, 1)
  assert.equal(evented.ok, true)
  assert.equal(run.items.find((item) => item.vm_id === 'vm-13').ok, true)
})

test('#163 A18: a failed hop keeps the old sample and backs off instead of retrying hot', async () => {
  let calls = 0
  const monitor = createUsageProbeMonitor({
    config: { concurrency: 1, stale_sec: 60 },
    listTargets: () => [live],
    accountForVm: () => ({ unified: {} }),
    isActive: () => true,
    probeOne: async () => {
      calls += 1
      return { ok: false }
    },
  })
  const first = await monitor.probeNow('vm-13')
  assert.equal(first.ok, false)
  const second = await monitor.probeNow('vm-13')
  assert.equal(second.reason, 'probe_backoff')
  assert.equal(calls, 1)
})

test('codex extra: an elapsed 5h reset schedules the one /usage hop', () => {
  const now = Date.parse('2026-11-26T12:22:00.000Z')
  const unified = codexUnifiedForUsageProbe({
    codex_5h_used_percent: 100,
    codex_5h_window_minutes: 300,
    codex_5h_reset_at: '2026-11-26T11:59:33.000Z',
    codex_7d_used_percent: 67,
    codex_7d_window_minutes: 10080,
    codex_7d_reset_at: '2026-12-02T03:13:55.000Z',
    codex_usage_updated_at: '2026-11-26T11:34:32.601Z',
  })
  assert.deepEqual(isUsageProbeDue({ unified }, { now }), { due: true, reason: 'extra_window_elapsed' })
})

test('codex extra: a fresh sample after the reset holds for the gap', () => {
  const now = Date.parse('2026-11-26T12:22:00.000Z')
  const unified = codexUnifiedForUsageProbe({
    codex_5h_used_percent: 2,
    codex_5h_window_minutes: 300,
    codex_5h_reset_at: '2026-11-26T11:59:33.000Z',
    codex_usage_updated_at: '2026-11-26T12:07:36.000Z',
  })
  assert.equal(isUsageProbeDue({ unified }, { now }).due, false)
})

test('codex extra: a window still in the future stays passive', () => {
  const now = Date.parse('2026-11-26T12:22:00.000Z')
  const unified = codexUnifiedForUsageProbe({
    codex_5h_used_percent: 40,
    codex_5h_window_minutes: 300,
    codex_5h_reset_at: '2026-11-26T16:00:00.000Z',
    codex_usage_updated_at: '2026-11-26T12:00:00.000Z',
  })
  assert.deepEqual(isUsageProbeDue({ unified }, { now }), { due: false, reason: 'list_passive_only' })
})

test('codex extra: empty extra degrades to the never-sampled hop', () => {
  assert.deepEqual(isUsageProbeDue({ unified: codexUnifiedForUsageProbe({}) }, { now: 0 }), {
    due: true,
    reason: 'never_sampled_official',
  })
})

test('codex extra: primary/secondary aliases classify into the 5h/7d windows', () => {
  const unified = codexUnifiedForUsageProbe({
    codex_primary_window_minutes: 10080,
    codex_primary_reset_at: '2026-12-02T03:13:55.000Z',
    codex_secondary_window_minutes: 300,
    codex_secondary_reset_at: '2026-11-26T11:59:33.000Z',
    codex_usage_updated_at: '2026-11-26T11:34:32.601Z',
  })
  assert.equal(unified.headers['5h'].reset, '2026-11-26T11:59:33.000Z')
  assert.equal(unified.headers['7d'].reset, '2026-12-02T03:13:55.000Z')
  assert.equal(unified.headers.sampled_at, '2026-11-26T11:34:32.601Z')
  assert.equal(unified.last_probe.at, '2026-11-26T11:34:32.601Z')
})

test('codex extra: the summarized slot shape (codex_usage view, no extra) drives the elapsed hop', () => {
  // listVms() summarizes: the slot-file extra is dropped, the built view stays.
  // The monitor must work from exactly that shape, not only from raw extra.
  const now = Date.parse('2026-11-26T12:22:00.000Z')
  const view = buildCodexUsageView(
    extraToCodexSnapshot({
      codex_5h_used_percent: 100,
      codex_5h_window_minutes: 300,
      codex_5h_reset_at: '2026-11-26T11:59:33.000Z',
      codex_7d_used_percent: 67,
      codex_7d_window_minutes: 10080,
      codex_7d_reset_at: '2026-12-02T03:13:55.000Z',
      codex_usage_updated_at: '2026-11-26T11:34:32.601Z',
    }),
  )
  const unified = codexUnifiedForUsageProbe(view)
  assert.deepEqual(isUsageProbeDue({ unified }, { now }), { due: true, reason: 'extra_window_elapsed' })
})

test('codex extra: a summarized slot without codex_usage stays never-sampled', () => {
  assert.deepEqual(isUsageProbeDue({ unified: codexUnifiedForUsageProbe(null) }, { now: 0 }), {
    due: true,
    reason: 'never_sampled_official',
  })
})

test('codex extra: an active codex slot with a stale sample hops before any reset elapses', () => {
  // The mid-window burn shape: the 5h window is still live (reset in the
  // future) but the newest sample is older than stale_sec. The elapsed-window
  // hop (#1951) never fires here; `isActive` covering codex slots makes this
  // `sample_stale` hop refresh the snapshot instead of serving on stale data.
  const now = Date.parse('2026-12-02T06:20:00.000Z')
  const unified = codexUnifiedForUsageProbe({
    codex_5h_used_percent: 0,
    codex_5h_window_minutes: 300,
    codex_5h_reset_at: '2026-12-02T10:33:53.000Z',
    codex_7d_used_percent: 16,
    codex_7d_window_minutes: 10080,
    codex_7d_reset_at: '2026-12-09T05:33:53.000Z',
    codex_usage_updated_at: '2026-12-02T02:15:29.484Z',
  })
  assert.deepEqual(isUsageProbeDue({ unified }, { now, staleMs: 300_000, active: true }), {
    due: true,
    reason: 'sample_stale',
  })
  assert.deepEqual(isUsageProbeDue({ unified }, { now, staleMs: 300_000, active: false }), {
    due: false,
    reason: 'list_passive_only',
  })
})

test('server.mjs usageProbeActive covers codex slots instead of returning false', () => {
  // server.mjs is the entry point and cannot be imported by tests; assert on
  // its source the same way test/unit/handover.test.mjs does. The codex
  // branch must consult the codex_vm sticky bindings — a blanket `return
  // // false` leaves the monitor blind to codex staleness (production
  // 2026-12-02: a pinned slot burned its 5h window mid-cycle and 400-ed for
  // 50 minutes because only the elapsed-window hop existed).
  const src = fs.readFileSync(new URL('../../src/server.mjs', import.meta.url), 'utf8')
  const start = src.indexOf('function usageProbeActive(')
  const end = src.indexOf('\n}', start)
  assert.ok(start > 0 && end > start, 'usageProbeActive must exist in src/server.mjs')
  const body = src.slice(start, end)
  assert.match(body, /isCodexVm\(vm\)/)
  assert.match(body, /formatNodeKey\('codex_vm'/)
  assert.doesNotMatch(body, /if \(isCodexVm\(vm\)\) return false/)
})

test('unconfirmed default-tier Claude slots stay due for /usage confirmation even after passive Extra headers (#2801)', () => {
  const now = Date.parse('2026-12-07T08:00:00.000Z')
  const vmDefault = { ...live, account_tier: 'pro', account_tier_source: 'default' }
  const passiveAccount = {
    unified: {
      headers: {
        '5h': { utilization: 0.25, status: 'allowed', reset: '2026-12-07T12:00:00.000Z' },
      },
    },
  }
  assert.deepEqual(isUsageProbeDue(passiveAccount, { now, vm: vmDefault }), {
    due: true,
    reason: 'unconfirmed_tier',
  })

  // Respects the 15m probe gap after a recent attempt, then stops once tier is confirmed.
  const recentAttempt = {
    unified: {
      ...passiveAccount.unified,
      last_probe: { at: '2026-12-07T07:55:00.000Z', ok: false },
    },
  }
  assert.equal(isUsageProbeDue(recentAttempt, { now, vm: vmDefault }).due, false)

  const confirmedVm = { ...live, account_tier: 'max', account_tier_source: 'profile' }
  assert.deepEqual(isUsageProbeDue(passiveAccount, { now, vm: confirmedVm }), {
    due: false,
    reason: 'list_passive_only',
  })
})

test('post_import probe unwraps buildProbeOne { ok: true, data: { ok: false } } failures, records backoff, and retries (#2801)', async () => {
  let slot = { ...live, id: 'vm-retry', account_tier: 'pro', account_tier_source: 'default' }
  let attempts = 0
  let confirmedResolve
  const confirmed = new Promise((resolve) => {
    confirmedResolve = resolve
  })

  const monitor = createUsageProbeMonitor({
    config: { enabled: false },
    retryBaseMs: 30,
    listTargets: () => [slot],
    accountForVm: () => ({ unified: {} }),
    probeOne: async () => {
      attempts += 1
      if (attempts < 3) {
        // Production `panel.buildProbeOne` wraps failed probes in `ok(data)` -> `{ ok: true, data: { ok: false, ... } }`.
        return {
          ok: true,
          data: {
            ok: false,
            source: 'vm-oauth-usage',
            rate_limited: true,
            error: '官方 /usage 限流，请稍后再试',
          },
        }
      }
      slot = { ...slot, account_tier: 'max', account_tier_source: 'profile' }
      confirmedResolve()
      return {
        ok: true,
        data: {
          ok: true,
          source: 'vm-oauth-usage',
          account_tier: 'max',
        },
      }
    },
  })

  try {
    assert.deepEqual(monitor.start(), { started: false, reason: 'disabled' })
    const first = await monitor.probeNow('vm-retry', 'post_import')
    assert.equal(first.ok, false)
    assert.equal(first.source, null)
    assert.equal(attempts, 1)

    // Immediate follow-up hop must observe active exponential backoff from the inner `data.ok === false` failure.
    const duringBackoff = await monitor.probeNow('vm-retry', 'event')
    assert.equal(duringBackoff.ok, false)
    assert.equal(duringBackoff.reason, 'probe_backoff')
    assert.equal(attempts, 1)

    let waitTimer = null
    try {
      await Promise.race([
        confirmed,
        new Promise((_, reject) => {
          waitTimer = setTimeout(() => reject(new Error('timed out waiting for post_import retry')), 800)
        }),
      ])
    } finally {
      clearTimeout(waitTimer)
    }
    assert.equal(attempts, 3)
    assert.equal(slot.account_tier, 'max')
    assert.equal(slot.account_tier_source, 'profile')
  } finally {
    monitor.stop()
  }
})

test('post_import retries stop after the cap, and stop() cancels a pending retry (#2801)', async () => {
  const failing = { ok: true, data: { ok: false, source: 'vm-oauth-usage', error: 'usage_unavailable' } }
  const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms))

  // Always failing: the first attempt plus 3 retries (backoff 10/20/40 ms) and then no more, however long we wait.
  let attempts = 0
  const capped = createUsageProbeMonitor({
    config: { enabled: false },
    retryBaseMs: 10,
    listTargets: () => [{ ...live, id: 'vm-cap', account_tier: 'pro', account_tier_source: 'default' }],
    accountForVm: () => ({ unified: {} }),
    probeOne: async () => {
      attempts += 1
      return failing
    },
  })
  try {
    await capped.probeNow('vm-cap', 'post_import')
    await sleep(500)
    assert.equal(attempts, 4, 'one attempt + 3 retries, then the retry chain ends')
  } finally {
    capped.stop()
  }

  // stop() with a retry still pending: it must not fire afterwards.
  let stopAttempts = 0
  const stopped = createUsageProbeMonitor({
    config: { enabled: false },
    retryBaseMs: 150,
    listTargets: () => [{ ...live, id: 'vm-stop', account_tier: 'pro', account_tier_source: 'default' }],
    accountForVm: () => ({ unified: {} }),
    probeOne: async () => {
      stopAttempts += 1
      return failing
    },
  })
  await stopped.probeNow('vm-stop', 'post_import')
  assert.equal(stopAttempts, 1)
  stopped.stop()
  await sleep(400)
  assert.equal(stopAttempts, 1, 'a stopped monitor must not run the pending retry')
})

test('commitImportedOauth schedules fallback post_import probe when scheduled official_cc finishes without confirming tier (#2801)', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-import-cc-fallback-'))
  try {
    const makeSlot = (vmId) => {
      const slotDir = path.join(root, 'vms', vmId)
      fs.mkdirSync(path.join(slotDir, 'cli-home', '.claude'), { recursive: true })
      const vmPath = path.join(root, 'vms', `${vmId}.json`)
      const existing = {
        id: vmId,
        name: vmId,
        status: 'running',
        runtime: { type: 'docker' },
        proxy: { id: 'px-1', host: '127.0.0.1', port: 1080, url: 'socks5h://127.0.0.1:1080' },
      }
      fs.writeFileSync(vmPath, JSON.stringify(existing))
      return { vmId, vmPath, existing }
    }

    // Case 1: official_cc was scheduled (`scheduled: true`), failed/exited before `onStats`, tier stayed `default` -> fallback probe fires.
    const probedIds = []
    let settleUnconfirmed
    const slot1 = makeSlot('vm-cc-unconfirmed')
    const { commitImportedOauth: commit1 } = createImportCommit({
      cfg: { paths: { project: root } },
      routingConfig: { official_cc: { enabled: true } },
      accountQuota: { rebindToVm() {}, clearGrantRevokeLeftover() {}, setAccountTier() {} },
      importWorkerCredential: async (exec, cred) => {
        writeWorkerCredentialFile(exec.homeDir, cred)
        return { ok: true, status: 200 }
      },
      probeUsageOne: (id) => {
        probedIds.push(id)
      },
      scheduleOfficialCcBootstrap: (opts) => {
        settleUnconfirmed = opts.onSettled
        return { scheduled: true, vmId: opts.vmId }
      },
    })
    const res1 = await commit1({
      ...slot1,
      fromNativeLogin: true,
      oauth: {
        access_token: 'sk-ant-oat01-CC-1',
        refresh_token: 'sk-ant-ort01-CC-1',
        expires_at: Math.floor(Date.now() / 1000) + 3600,
        email: 'cc1@example.org',
        account_uuid: 'acct-cc-1',
        org_uuid: 'org-cc-1',
      },
    })
    assert.equal(res1.ok, true)
    assert.equal(res1.official_cc_bootstrap?.scheduled, true)
    assert.deepEqual(probedIds, [], 'must wait for scheduled official_cc before firing fallback probe')
    await settleUnconfirmed({ ok: false, error: 'hello_timeout' })
    assert.deepEqual(probedIds, ['vm-cc-unconfirmed'])

    // Case 2: official_cc was scheduled and confirmed tier via `onStats` (`profile`) -> `onSettled` must not double-probe.
    const probedConfirmed = []
    let ccHooks
    const slot2 = makeSlot('vm-cc-confirmed')
    const { commitImportedOauth: commit2 } = createImportCommit({
      cfg: { paths: { project: root } },
      routingConfig: { official_cc: { enabled: true } },
      accountQuota: {
        rebindToVm() {},
        clearGrantRevokeLeftover() {},
        setAccountTier() {},
        ingestOAuthUsage() {},
      },
      importWorkerCredential: async (exec, cred) => {
        writeWorkerCredentialFile(exec.homeDir, cred)
        return { ok: true, status: 200 }
      },
      probeUsageOne: (id) => {
        probedConfirmed.push(id)
      },
      scheduleOfficialCcBootstrap: (opts) => {
        ccHooks = opts
        return { scheduled: true, vmId: opts.vmId }
      },
    })
    const res2 = await commit2({
      ...slot2,
      fromNativeLogin: true,
      oauth: {
        access_token: 'sk-ant-oat01-CC-2',
        refresh_token: 'sk-ant-ort01-CC-2',
        expires_at: Math.floor(Date.now() / 1000) + 3600,
        email: 'cc2@example.org',
        account_uuid: 'acct-cc-2',
        org_uuid: 'org-cc-2',
      },
    })
    assert.equal(res2.ok, true)
    ccHooks.onStats({ account_tier: 'max', account_tier_source: 'profile', limits_present: true })
    await ccHooks.onSettled({ ok: true })
    assert.deepEqual(probedConfirmed, [])

    // Case 2b: the scheduler declines to run official_cc on its own (disabled / already initialized / arch mismatch),
    // so no `onSettled` will ever come: the import must fall back to the usage probe immediately.
    const probedDeclined = []
    const slot2b = makeSlot('vm-cc-declined')
    const { commitImportedOauth: commit2b } = createImportCommit({
      cfg: { paths: { project: root } },
      routingConfig: { official_cc: { enabled: true } },
      accountQuota: { rebindToVm() {}, clearGrantRevokeLeftover() {}, setAccountTier() {} },
      importWorkerCredential: async (exec, cred) => {
        writeWorkerCredentialFile(exec.homeDir, cred)
        return { ok: true, status: 200 }
      },
      probeUsageOne: (id) => {
        probedDeclined.push(id)
      },
      scheduleOfficialCcBootstrap: () => ({ scheduled: false, reason: 'already_initialized' }),
    })
    const res2b = await commit2b({
      ...slot2b,
      fromNativeLogin: true,
      oauth: {
        access_token: 'sk-ant-oat01-CC-2b',
        refresh_token: 'sk-ant-ort01-CC-2b',
        expires_at: Math.floor(Date.now() / 1000) + 3600,
        email: 'cc2b@example.org',
        account_uuid: 'acct-cc-2b',
        org_uuid: 'org-cc-2b',
      },
    })
    assert.equal(res2b.ok, true)
    assert.equal(res2b.official_cc_bootstrap?.scheduled, false)
    assert.deepEqual(probedDeclined, ['vm-cc-declined'])

    // Case 3: the tier confirmed by `onStats` also syncs inherited concurrency AND RPM through the injected appliers.
    const conc = []
    const rpm = []
    let statsHooks
    const slot3 = makeSlot('vm-cc-sync')
    const { commitImportedOauth: commit3 } = createImportCommit({
      cfg: { paths: { project: root } },
      routingConfig: {
        official_cc: { enabled: true },
        tiers: { pro: { max_concurrency: 2, max_rpm: 12 }, max: { max_concurrency: 10, max_rpm: 60 } },
      },
      accountQuota: {
        rebindToVm() {},
        clearGrantRevokeLeftover() {},
        setAccountTier() {},
        ingestOAuthUsage() {},
      },
      applyVmConcurrency: (id, n, o) => conc.push([id, n, o]),
      applyVmRpm: (id, n, o) => rpm.push([id, n, o]),
      importWorkerCredential: async (exec, cred) => {
        writeWorkerCredentialFile(exec.homeDir, cred)
        return { ok: true, status: 200 }
      },
      probeUsageOne: () => {},
      scheduleOfficialCcBootstrap: (opts) => {
        statsHooks = opts
        return { scheduled: true, vmId: opts.vmId }
      },
    })
    const res3 = await commit3({
      ...slot3,
      fromNativeLogin: true,
      oauth: {
        access_token: 'sk-ant-oat01-CC-3',
        refresh_token: 'sk-ant-ort01-CC-3',
        expires_at: Math.floor(Date.now() / 1000) + 3600,
        email: 'cc3@example.org',
        account_uuid: 'acct-cc-3',
        org_uuid: 'org-cc-3',
      },
    })
    assert.equal(res3.ok, true)
    statsHooks.onStats({ account_tier: 'max', account_tier_source: 'profile', limits_present: true })
    assert.deepEqual(conc, [['vm-cc-sync', 10, { override: false }]])
    assert.deepEqual(rpm, [['vm-cc-sync', 60, { override: false }]])
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})
