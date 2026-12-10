import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'
import { applyClearUnschedulable, applyScheduleOff } from '../../src/lib/pool/schedule-state.mjs'
import {
  classifySlot,
  createSlotJudge,
  probeOutcome,
  HEAL_MAX_PER_DAY,
  MAX_CHECKS_PER_TICK,
  slotAvailability,
  RECHECK_AFTER_MS,
  REFRESH_FAILING_EVERY_MS,
  RELOCK_WINDOW_MS,
} from '../../src/lib/vm/slot-judge.mjs'

const MIN = 60_000
const T0 = Date.parse('2026-12-09T10:00:00Z')

const claude = (id, extra = {}) => ({ id, platform: 'anthropic', claude: { email: `${id}@x` }, ...extra })
const dead = (id, reason = 'oauth_revoked', at = new Date(T0).toISOString()) =>
  claude(id, { unschedulable: { reason, at } })

function harness({
  vms = [],
  live = {},
  settings = {},
  refresh,
  probe,
  leader = true,
  extra = {},
  stateFile = null,
} = {}) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'slot-judge-'))
  const store = new Map(vms.map((v) => [v.id, structuredClone(v)]))
  let clock = T0
  const calls = { unrest: [], cleared: [], marked: [], refresh: [], probe: [], retire: [], events: [] }
  const judge = createSlotJudge({
    listVmIds: () => [...store.keys()],
    getVm: (id) => (store.has(id) ? structuredClone(store.get(id)) : null),
    patchVm: (id, fn) => {
      const rec = structuredClone(store.get(id))
      if (fn(rec) === false) return null
      store.set(id, rec)
      return rec
    },
    liveNodes: async () => new Map(Object.entries(live)),
    refreshCredential: async (vm) => {
      calls.refresh.push(vm.id)
      return refresh ? refresh(vm) : { ok: false, code: 'invalid_grant' }
    },
    probe: async (vm) => {
      calls.probe.push(vm.id)
      return probe ? probe(vm) : { ok: false, error: 'timeout' }
    },
    unrest: (id) => calls.unrest.push(id),
    clearUnschedulable: (id) => {
      calls.cleared.push(id)
      const rec = store.get(id)
      delete rec.unschedulable
    },
    setUnschedulable: (id, reason) => {
      calls.marked.push([id, reason])
      store.get(id).unschedulable = { reason, at: new Date(clock).toISOString() }
    },
    beginRetire: async (id) => {
      calls.retire.push(id)
      return { ok: true }
    },
    recordEvent: (ev) => calls.events.push(ev),
    getSettings: () => settings,
    isLeader: () => leader,
    stateFile: stateFile || path.join(dir, 'judge.json'),
    ...extra,
    now: () => clock,
    log: { warn() {} },
  })
  judge.start()
  return {
    judge,
    store,
    calls,
    vm: (id) => store.get(id),
    advance: (ms) => {
      clock += ms
    },
    cleanup: () => {
      judge.stop()
      fs.rmSync(dir, { recursive: true, force: true })
    },
  }
}

test('classifySlot: one class per signal', () => {
  assert.equal(classifySlot(dead('a')).class, 'terminal')
  assert.equal(classifySlot(dead('a', 'organization_disabled')).class, 'terminal')
  assert.equal(
    classifySlot(claude('a', { platform: 'openai', unschedulable: { reason: 'oauth_revoked' } })).class,
    'terminal',
  )
  assert.equal(classifySlot(claude('a', { unschedulable: { reason: 'no_credential' } })).class, 'no_credential')
  assert.equal(classifySlot(claude('a', { unschedulable: { reason: 'runtime_start_failed' } })).class, 'runtime')
  assert.equal(classifySlot(claude('a', { unschedulable: { reason: 'credential_refresh_failed' } })).class, 'unknown')
  const lock = { unavailable_reasons: ['auth_dead'] }
  assert.equal(classifySlot(claude('a'), { liveNode: lock, now: T0 }).class, 'control_lock')
  assert.equal(
    classifySlot(claude('a', { schedule_off: true }), { liveNode: lock }).class,
    'healthy',
    'operator off is not a lock',
  )
  assert.equal(
    classifySlot(claude('a', { claude: { expires_at: new Date(T0 - 1000).toISOString() } }), {
      liveNode: lock,
      now: T0,
    }).class,
    'healthy',
    'an expired credential is not a control-plane lock',
  )
  assert.equal(classifySlot(claude('a'), { liveNode: { unavailable_reasons: ['auth_cooldown'] } }).class, 'healthy')
  for (const r of ['quota_gate_reached', 'rate_limited_429', 'node_cooldown:quota_exhausted', 'quota_7d_header'])
    assert.equal(classifySlot(claude('a'), { liveNode: { restrict_reasons: [r] } }).class, 'quota', r)
  assert.equal(classifySlot(claude('a', { schedule_hold: { reason: 'proxy_cooldown' } })).class, 'proxy')
  assert.equal(classifySlot(claude('a'), { liveNode: { unavailable_reasons: ['permanent_ban'] } }).class, 'unknown')
  assert.equal(classifySlot(claude('a')).class, 'healthy')
})

test('state layer: quarantine survives the schedule switch, a background refresh and an operator clear', () => {
  const vm = dead('a')
  vm.lifecycle = { state: 'quarantined', since: 'x' }
  applyScheduleOff(vm, false)
  assert.equal(vm.unschedulable.reason, 'oauth_revoked')
  applyClearUnschedulable(vm, { by: 'operator' })
  applyClearUnschedulable(vm, { by: 'credential_present' })
  assert.equal(vm.unschedulable.reason, 'oauth_revoked')
  applyClearUnschedulable(vm, { by: 'credential_import' })
  assert.equal(vm.unschedulable, undefined, 'a credential import re-verifies the account')
  const retiring = dead('b')
  retiring.lifecycle = { state: 'retiring' }
  applyClearUnschedulable(retiring, { by: 'credential_import' })
  assert.equal(retiring.unschedulable.reason, 'oauth_revoked')
})

test('a new terminal death is quarantined with evidence, and an early refresh that works releases it', async (t) => {
  const h = harness({ vms: [claude('a')], refresh: () => ({ ok: true }) })
  t.after(h.cleanup)
  await h.judge.runNow()
  h.advance(30_000)
  h.vm('a').unschedulable = {
    reason: 'oauth_invalid_grant',
    at: new Date(T0 + 30_000).toISOString(),
    detail: '401 invalid_grant',
  }
  await h.judge.runNow()
  const lc = h.vm('a').lifecycle
  assert.equal(lc.state, 'quarantined')
  assert.equal(lc.evidence[0].code, 'oauth_invalid_grant')
  assert.equal(lc.evidence[0].detail, '401 invalid_grant')
  assert.equal(Date.parse(lc.recheck.due_at), T0 + 30_000 + RECHECK_AFTER_MS)
  assert.ok(!lc.migrated)
  assert.deepEqual(
    h.calls.events.map((e) => e.eventType),
    ['lifecycle_quarantined'],
  )
  h.advance(RECHECK_AFTER_MS - MIN)
  await h.judge.runNow()
  assert.deepEqual(h.calls.refresh, [], 'not before the recheck is due')
  h.advance(2 * MIN)
  await h.judge.runNow()
  assert.deepEqual(h.calls.refresh, ['a'])
  assert.equal(h.vm('a').lifecycle.state, 'active')
  assert.deepEqual(h.calls.cleared, ['a'])
  assert.deepEqual(h.calls.unrest, ['a'])
  assert.equal(h.judge.stats().false_death, 1)
})

test('a refresh that fails with invalid_grant confirms a token-level death; organization_disabled is probed and account-level', async (t) => {
  const h = harness({
    vms: [claude('a'), claude('b')],
    refresh: () => ({ ok: false, code: 'oauth_invalid_grant', error: 'invalid_grant', exclusive: true }),
    probe: () => ({ ok: false, error: 'organization_disabled: this organization has been disabled' }),
  })
  t.after(h.cleanup)
  await h.judge.runNow()
  h.vm('a').unschedulable = { reason: 'oauth_revoked', at: new Date(T0 + 1).toISOString() }
  h.vm('b').unschedulable = { reason: 'organization_disabled', at: new Date(T0 + 1).toISOString() }
  h.advance(MIN)
  await h.judge.runNow()
  h.advance(RECHECK_AFTER_MS)
  await h.judge.runNow()
  assert.deepEqual(h.calls.refresh, ['a'])
  assert.deepEqual(h.calls.probe, ['b'])
  assert.equal(h.vm('a').lifecycle.recheck.death_level, 'token')
  assert.equal(h.vm('b').lifecycle.recheck.death_level, 'account')
  assert.equal(h.vm('a').lifecycle.state, 'quarantined')
  // A confirmed death is not rechecked again.
  h.advance(2 * 86_400_000)
  await h.judge.runNow()
  assert.equal(h.calls.refresh.length, 1)
})

test('an organization_disabled recheck during the probe backoff is inconclusive, never alive; the real wording is dead', async (t) => {
  // Passive headers (probe backoff) and a rate-limited answer from cached windows report ok: true.
  assert.deepEqual(probeOutcome({ ok: true, via: 'passive-headers' }), {
    ok: false,
    inconclusive: true,
    code: null,
    error: null,
  })
  assert.equal(probeOutcome({ ok: true, rate_limited: true }).inconclusive, true)
  assert.equal(probeOutcome({ ok: true, via: 'socks5' }).ok, true)
  let answer = probeOutcome({ ok: true, via: 'passive-headers' })
  const h = harness({ vms: [claude('b')], probe: () => answer })
  t.after(h.cleanup)
  await h.judge.runNow()
  h.vm('b').unschedulable = { reason: 'organization_disabled', at: new Date(T0 + 1).toISOString() }
  h.advance(MIN)
  await h.judge.runNow()
  h.advance(RECHECK_AFTER_MS)
  await h.judge.runNow()
  assert.equal(h.vm('b').lifecycle.state, 'quarantined')
  assert.equal(h.vm('b').lifecycle.recheck.result, 'inconclusive')
  assert.deepEqual(h.calls.cleared, [])
  // The next check reaches upstream, which answers with its own wording.
  answer = probeOutcome({ ok: false, error: 'OAuth authentication is currently not allowed for this organization.' })
  h.advance(86_400_000)
  await h.judge.runNow()
  assert.equal(h.vm('b').lifecycle.recheck.result, 'dead')
  assert.equal(h.vm('b').lifecycle.recheck.death_level, 'account')
})

test('deaths from before this process started are migrated: quarantined, but not counted for the breaker', async (t) => {
  const old = new Date(T0 - 86_400_000).toISOString()
  const h = harness({ vms: Array.from({ length: 12 }, (_, i) => dead(`d${i}`, 'oauth_revoked', old)) })
  t.after(h.cleanup)
  await h.judge.runNow()
  assert.ok([...h.store.values()].every((v) => v.lifecycle.state === 'quarantined' && v.lifecycle.migrated))
  assert.equal(h.judge.breakerTripped(), false)
})

test('more than max(5, 10%) new quarantines in an hour trips the breaker; auto retire waits for a reset', async (t) => {
  const h = harness({ vms: Array.from({ length: 20 }, (_, i) => claude(`s${i}`)) })
  t.after(h.cleanup)
  await h.judge.runNow()
  for (let i = 0; i < 6; i++)
    h.vm(`s${i}`).unschedulable = { reason: 'oauth_revoked', at: new Date(T0 + MIN).toISOString() }
  h.advance(2 * MIN)
  await h.judge.runNow()
  assert.equal(h.judge.breakerTripped(), true)
  assert.equal(h.judge.breaker().count, 6)
  h.judge.resetBreaker('ops')
  assert.equal(h.judge.breakerTripped(), false)
})

test('a control-plane lock is unrested; a relock right after stops self-heal; the daily limit holds', async (t) => {
  const lock = { unavailable_reasons: ['auth_dead'] }
  const h = harness({ vms: [claude('a'), claude('b')], live: { a: lock, b: lock } })
  t.after(h.cleanup)
  await h.judge.runNow()
  assert.deepEqual(h.calls.unrest, ['a', 'b'])
  assert.equal(h.vm('a').lifecycle.state, 'degraded')
  assert.equal(h.vm('a').lifecycle.class, 'control_lock')
  h.advance(RELOCK_WINDOW_MS - 1000)
  await h.judge.runNow()
  assert.equal(h.calls.unrest.length, 2, 'locked again within the window: no second unrest')
  assert.equal(h.vm('a').lifecycle.heal.stopped, 'relocked')
  assert.deepEqual(
    h.judge.stats().heal_stopped.map((x) => x.id),
    ['a', 'b'],
  )

  const h2 = harness({ vms: [claude('c')], live: { c: lock } })
  t.after(h2.cleanup)
  for (let i = 0; i < HEAL_MAX_PER_DAY + 2; i++) {
    await h2.judge.runNow()
    h2.advance(RELOCK_WINDOW_MS + MIN)
  }
  assert.equal(h2.calls.unrest.length, HEAL_MAX_PER_DAY)
  assert.equal(h2.vm('c').lifecycle.heal.stopped, 'daily_limit')
})

test('a degraded slot that is healthy again goes back to active', async (t) => {
  const live = { a: { restrict_reasons: ['proxy_cooldown'] } }
  const h = harness({ vms: [claude('a')], live })
  t.after(h.cleanup)
  await h.judge.runNow()
  assert.equal(h.vm('a').lifecycle.class, 'proxy')
  delete live.a
  await h.judge.runNow()
  assert.equal(h.vm('a').lifecycle.state, 'active')
  assert.deepEqual(
    h.calls.events.map((e) => e.eventType),
    ['lifecycle_degraded', 'lifecycle_active'],
  )
})

test('manual quarantine holds the slot; restore needs a recheck that is not a death', async (t) => {
  let alive = false
  const h = harness({
    vms: [claude('a')],
    probe: () => (alive ? { ok: true } : { ok: false, error: 'organization_disabled' }),
  })
  t.after(h.cleanup)
  const q = h.judge.quarantine('a', { actor: 'ops', note: 'suspicious' })
  assert.equal(q.ok, true)
  assert.deepEqual(h.calls.marked, [['a', 'quarantined']])
  assert.equal(h.vm('a').lifecycle.manual.by, 'ops')
  const r1 = await h.judge.restore('a', { actor: 'ops' })
  assert.equal(r1.ok, true, 'a manual quarantine is lifted unless the recheck proves a death')
  h.judge.quarantine('a', { actor: 'ops' })
  h.vm('a').lifecycle.manual = null
  h.vm('a').lifecycle.reason = 'organization_disabled'
  const r2 = await h.judge.restore('a')
  assert.equal(r2.code, 'recheck_failed')
  alive = true
  const dry = await h.judge.restore('a', { dryRun: true })
  assert.equal(dry.dry_run, true)
  assert.equal(h.vm('a').lifecycle.state, 'quarantined')
  assert.equal((await h.judge.restore('a')).ok, true)
  assert.equal(h.vm('a').lifecycle.state, 'active')
  assert.equal((await h.judge.restore('a')).code, 'not_quarantined')
})

test('automatic retirement is off by default; when on it takes only account-level deaths past the grace period', async (t) => {
  const settings = {}
  const h = harness({
    vms: [claude('acct'), claude('tok')],
    settings,
    refresh: () => ({ ok: false, error: 'invalid_grant' }),
    probe: () => ({ ok: false, error: 'organization_disabled' }),
  })
  t.after(h.cleanup)
  await h.judge.runNow()
  h.vm('acct').unschedulable = { reason: 'organization_disabled', at: new Date(T0 + 1).toISOString() }
  h.vm('tok').unschedulable = { reason: 'oauth_revoked', at: new Date(T0 + 1).toISOString() }
  h.advance(MIN)
  await h.judge.runNow()
  h.advance(RECHECK_AFTER_MS)
  await h.judge.runNow()
  h.advance(8 * 86_400_000)
  await h.judge.runNow()
  assert.deepEqual(h.calls.retire, [], 'off by default')
  settings.auto_retire = 'account_level'
  await h.judge.runNow()
  assert.deepEqual(h.calls.retire, ['acct'])
})

test('Gemini environments and retiring slots are left alone; a standby does nothing', async (t) => {
  const h = harness({ vms: [dead('gemini-x'), { ...dead('r'), lifecycle: { state: 'retiring' } }] })
  t.after(h.cleanup)
  await h.judge.runNow()
  assert.equal(h.vm('gemini-x').lifecycle, undefined)
  assert.equal(h.vm('r').lifecycle.state, 'retiring')
  const s = harness({ vms: [dead('a')], leader: false })
  t.after(s.cleanup)
  s.judge.tick()
  await new Promise((r) => setTimeout(r, 10))
  assert.equal(s.vm('a').lifecycle, undefined)
})

test('Integration PATCH schedulable=true on a quarantined slot is refused with slot_quarantined', async () => {
  const { validateAfoVmPatchFields } = await import('../../src/lib/afo/integration-ext.mjs')
  const currentVm = { ...dead('a'), lifecycle: { state: 'quarantined' } }
  const r = validateAfoVmPatchFields({ body: { schedulable: true }, currentVm, role: 'admin' })
  assert.equal(r.status, 409)
  assert.equal(r.code, 'slot_quarantined')
  const off = validateAfoVmPatchFields({ body: { schedulable: false }, currentVm, role: 'admin' })
  assert.equal(off.ok, true)
})

test('an operator credential import ends a quarantine; a background refresh does not', async () => {
  const { restoreScheduleAfterLiveCredential } = await import('../../src/lib/oauth/oauth-credentials.mjs')
  const make = () => ({
    ...dead('a'),
    claude: { has_access: true, has_refresh: true },
    lifecycle: { state: 'quarantined', since: 'x', evidence: [{ code: 'oauth_revoked' }] },
  })
  const bg = restoreScheduleAfterLiveCredential(make())
  assert.equal(bg.lifecycle.state, 'quarantined')
  assert.equal(bg.unschedulable.reason, 'oauth_revoked')
  const op = restoreScheduleAfterLiveCredential(make(), { operatorImport: true })
  assert.equal(op.lifecycle.state, 'active')
  assert.equal(op.lifecycle.reason, 'reimported')
  assert.equal(op.unschedulable, undefined)
})

test('a death the refresh itself returned on its only guarded send is final; any other invalid_grant is refreshed again', async (t) => {
  let answer = { ok: false, code: 'invalid_grant', error: 'invalid_grant', exclusive: false }
  const h = harness({ vms: [claude('a'), claude('b')], refresh: () => answer })
  t.after(h.cleanup)
  await h.judge.runNow()
  const detail = (exclusive) => ({ status: 400, code: 'invalid_grant', message: 'Refresh token not found', exclusive })
  for (const id of ['a', 'b']) {
    h.vm(id).unschedulable = { reason: 'oauth_invalid_grant', at: new Date(T0 + 1).toISOString() }
    h.vm(id).claude.refresh_error = 'invalid_grant'
  }
  h.vm('a').claude.refresh_error_detail = detail(true)
  h.vm('b').claude.refresh_error_detail = detail(false) // e.g. two sends in one run: may be a rotation race
  h.advance(MIN)
  await h.judge.runNow()
  h.advance(RECHECK_AFTER_MS)
  await h.judge.runNow()
  assert.deepEqual(h.calls.refresh, ['b'], 'a is not sent again; b gets a forced refresh')
  assert.equal(h.vm('a').lifecycle.recheck.result, 'dead')
  assert.equal(h.vm('a').lifecycle.recheck.death_level, 'token')
  assert.equal(h.vm('b').lifecycle.recheck.result, 'inconclusive', 'a shared rejection again is still not final')
  // The daily keep-alive refresh, this time the only guarded send, settles it.
  answer = { ok: false, code: 'invalid_grant', error: 'invalid_grant', exclusive: true }
  h.advance(86_400_000)
  await h.judge.runNow()
  assert.equal(h.vm('b').lifecycle.recheck.result, 'dead')
})

test('a credential import ends a quarantine on every path: Codex, and Claude with no unschedulable reason left', async (t) => {
  const project = fs.mkdtempSync(path.join(os.tmpdir(), 'slot-judge-import-'))
  fs.mkdirSync(path.join(project, 'vms'))
  t.after(() => fs.rmSync(project, { recursive: true, force: true }))
  const { clearUnschedulable, getVm } = await import('../../src/lib/vm/vm-registry.mjs')
  const { restoreScheduleAfterLiveCredential } = await import('../../src/lib/oauth/oauth-credentials.mjs')
  const quarantined = { state: 'quarantined', since: new Date(T0).toISOString(), reason: 'oauth_revoked' }
  const codex = {
    id: 'cx-1',
    platform: 'openai',
    unschedulable: { reason: 'oauth_revoked', at: new Date(T0).toISOString() },
    lifecycle: quarantined,
  }
  const codexBare = { id: 'cx-2', platform: 'openai', lifecycle: quarantined }
  for (const v of [codex, codexBare]) fs.writeFileSync(path.join(project, 'vms', `${v.id}.json`), JSON.stringify(v))
  // The Codex import path (panel-routes) clears with by: credential_import.
  clearUnschedulable(project, 'cx-1', { by: 'credential_import' })
  clearUnschedulable(project, 'cx-2', { by: 'credential_import' })
  for (const id of ['cx-1', 'cx-2']) {
    const vm = getVm(project, id, { mergeRuntime: false })
    assert.equal(vm.lifecycle.state, 'active', id)
    assert.equal(vm.lifecycle.reason, 'reimported', id)
    assert.equal(vm.unschedulable, undefined, id)
  }
  // A background clear (no import) keeps it.
  const kept = { ...structuredClone(codex), id: 'cx-3' }
  fs.writeFileSync(path.join(project, 'vms', 'cx-3.json'), JSON.stringify(kept))
  clearUnschedulable(project, 'cx-3', { by: 'operator' })
  assert.equal(getVm(project, 'cx-3', { mergeRuntime: false }).lifecycle.state, 'quarantined')
  // Claude: quarantined, the unschedulable reason already gone, then an operator import.
  const claudeVm = {
    id: 'cf-1',
    claude: { access_token: 'a', refresh_token: 'r', expires_at: T0 + 3600_000 },
    lifecycle: structuredClone(quarantined),
  }
  restoreScheduleAfterLiveCredential(claudeVm, { operatorImport: true })
  assert.equal(claudeVm.lifecycle.state, 'active')
  const bg = { ...structuredClone(claudeVm), lifecycle: structuredClone(quarantined) }
  restoreScheduleAfterLiveCredential(bg)
  assert.equal(bg.lifecycle.state, 'quarantined', 'a background refresh does not end it')
})

const HOUR = 3600_000
const failingVm = (id, { since = T0 - 2 * HOUR, expired = true, code = 'refresh_failed' } = {}) =>
  claude(id, {
    claude: {
      email: `${id}@x`,
      expires_at: new Date(expired ? T0 - HOUR : T0 + 10 * HOUR).toISOString(),
      refresh_error: code,
      refresh_error_detail: {
        since: new Date(since).toISOString(),
        status: 400,
        code,
        message: 'OAuth refresh failed',
      },
    },
  })

test('classify refresh_failing: a non-transient refresh failure over an hour with an expired credential or a Rust auth verdict', () => {
  const c = (vm, live = null) => classifySlot(vm, { liveNode: live, now: T0 }).class
  assert.equal(c(failingVm('a')), 'refresh_failing')
  assert.equal(c(failingVm('a', { since: T0 - 30 * MIN })), 'healthy', 'under an hour')
  assert.equal(c(failingVm('a', { expired: false })), 'healthy', 'credential still valid, no Rust verdict')
  assert.equal(c(failingVm('a', { expired: false }), { unschedulable_reason: 'permanent_ban' }), 'refresh_failing')
  assert.equal(c(failingVm('a', { code: 'worker_upgrade_required' })), 'healthy')
  const v = classifySlot(failingVm('a'), { now: T0 })
  assert.deepEqual([v.evidence.status, v.evidence.upstream_code], [400, 'refresh_failed'])
})

test('refresh_failing: one forced refresh per 6 hours; success heals it, a rejection quarantines it next tick', async (t) => {
  let answer = { ok: false, code: 'refresh_failed', error: 'OAuth refresh failed' }
  const h = harness({ vms: [failingVm('a'), failingVm('b')], refresh: () => answer })
  t.after(h.cleanup)
  await h.judge.runNow()
  assert.deepEqual(h.calls.refresh, ['a', 'b'])
  assert.equal(h.vm('a').lifecycle.state, 'degraded')
  assert.equal(h.vm('a').lifecycle.class, 'refresh_failing')
  assert.equal(h.vm('a').lifecycle.evidence[0].source, 'refresh_check')
  h.advance(HOUR)
  await h.judge.runNow()
  assert.equal(h.calls.refresh.length, 2, 'not again within 6 hours')
  // a: refresh works (the refresh path clears refresh_error itself).
  answer = { ok: true }
  h.advance(REFRESH_FAILING_EVERY_MS)
  h.vm('b').claude.refresh_error_detail.since = new Date(T0 - 2 * HOUR).toISOString()
  await h.judge.runNow()
  assert.equal(h.vm('a').lifecycle.state, 'active')
  assert.equal(h.vm('a').lifecycle.reason, 'refresh_recovered')
  // b: the next check is rejected; the refresh path parks it and the following tick quarantines it.
  h.vm('b').lifecycle = { state: 'degraded', class: 'refresh_failing', since: new Date(T0).toISOString() }
  answer = { ok: false, code: 'invalid_grant', exclusive: true }
  h.advance(REFRESH_FAILING_EVERY_MS)
  await h.judge.runNow()
  h.vm('b').unschedulable = {
    reason: 'oauth_invalid_grant',
    at: new Date(T0 + 2 * REFRESH_FAILING_EVERY_MS + HOUR).toISOString(),
  }
  h.advance(MIN)
  await h.judge.runNow()
  assert.equal(h.vm('b').lifecycle.state, 'quarantined')
})

test('refresh_failing counts for the breaker: a batch of failing slots trips it', async (t) => {
  const vms = Array.from({ length: 7 }, (_, i) => failingVm(`f${i}`))
  const h = harness({ vms, refresh: () => ({ ok: false, code: 'refresh_failed' }) })
  t.after(h.cleanup)
  await h.judge.runNow()
  assert.equal(h.judge.breakerTripped(), true)
})

test('the breaker counts slots, not events: one slot flapping cannot trip it', async (t) => {
  const h = harness({ vms: [claude('a'), claude('b')], refresh: () => ({ ok: true }) })
  t.after(h.cleanup)
  await h.judge.runNow()
  for (let i = 0; i < 8; i++) {
    h.vm('a').unschedulable = { reason: 'oauth_revoked', at: new Date(T0 + i * 8 * MIN + 1).toISOString() }
    h.advance(MIN)
    await h.judge.runNow()
    h.advance(RECHECK_AFTER_MS)
    await h.judge.runNow()
  }
  assert.equal(h.judge.breakerTripped(), false)
})

test('a slot released by a recheck twice within a day stays quarantined for a person', async (t) => {
  const h = harness({ vms: [claude('a')], refresh: () => ({ ok: true }) })
  t.after(h.cleanup)
  await h.judge.runNow()
  for (let i = 0; i < 2; i++) {
    h.vm('a').unschedulable = { reason: 'oauth_revoked', at: new Date(T0 + i * 10 * MIN + 1).toISOString() }
    h.advance(MIN)
    await h.judge.runNow()
    h.advance(RECHECK_AFTER_MS)
    await h.judge.runNow()
  }
  assert.equal(h.vm('a').lifecycle.state, 'quarantined')
  assert.equal(h.vm('a').lifecycle.review, 'flapping')
  assert.equal(h.calls.refresh.length, 2)
  h.advance(2 * 86_400_000)
  await h.judge.runNow()
  assert.equal(h.calls.refresh.length, 2, 'no automatic check while a person reviews it')
})

test('a breaker reset while a tick runs is not overwritten by that tick', async (t) => {
  let gate = null
  const h = harness({
    vms: Array.from({ length: 7 }, (_, i) => claude(`d${i}`)),
    refresh: () => (gate ? gate.then(() => ({ ok: false, code: 'timeout' })) : { ok: false, code: 'timeout' }),
  })
  t.after(h.cleanup)
  await h.judge.runNow()
  for (let i = 0; i < 7; i++)
    h.vm(`d${i}`).unschedulable = { reason: 'oauth_revoked', at: new Date(T0 + 1).toISOString() }
  h.advance(MIN)
  await h.judge.runNow()
  assert.equal(h.judge.breakerTripped(), true)
  // The next tick blocks inside its first recheck; the operator resets meanwhile.
  let open
  gate = new Promise((r) => {
    open = r
  })
  h.advance(RECHECK_AFTER_MS)
  const tick = h.judge.runNow()
  await new Promise((r) => setImmediate(r))
  assert.equal(h.judge.running, true)
  h.judge.resetBreaker('tester')
  open()
  await tick
  assert.equal(h.judge.breakerTripped(), false, 'the reset stays')
  assert.ok(h.calls.refresh.length >= 1, 'the tick did recheck')
})

test('at most MAX_CHECKS_PER_TICK rechecks per tick; the rest wait for the next', async (t) => {
  const vms = Array.from({ length: MAX_CHECKS_PER_TICK + 5 }, (_, i) => claude(`m${i}`))
  const h = harness({ vms, refresh: () => ({ ok: false, code: 'timeout' }), settings: {} })
  t.after(h.cleanup)
  await h.judge.runNow()
  for (const v of vms)
    h.vm(v.id).unschedulable = { reason: 'oauth_revoked', at: new Date(T0 - 86_400_000).toISOString() }
  h.advance(MIN)
  await h.judge.runNow()
  h.advance(RECHECK_AFTER_MS)
  await h.judge.runNow()
  assert.equal(h.calls.refresh.length, MAX_CHECKS_PER_TICK)
  h.advance(MIN)
  await h.judge.runNow()
  assert.equal(h.calls.refresh.length, MAX_CHECKS_PER_TICK + 5)
})

test('the first run is kept in the state file: a death during a blue/green gap is a new incident', async (t) => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'slot-judge-first-'))
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }))
  const stateFile = path.join(dir, 'judge.json')
  const a = harness({ vms: [claude('x')], stateFile })
  await a.judge.runNow()
  a.cleanup()
  // The new colour starts 30 minutes later; a slot died 10 minutes before that.
  const b = harness({ vms: [dead('y', 'oauth_revoked', new Date(T0 + 20 * MIN).toISOString())], stateFile })
  t.after(b.cleanup)
  b.advance(30 * MIN)
  await b.judge.runNow()
  assert.equal(b.vm('y').lifecycle.state, 'quarantined')
  assert.equal(b.vm('y').lifecycle.migrated, undefined, 'not migrated: the judge was already running then')
  assert.equal(JSON.parse(fs.readFileSync(stateFile, 'utf8')).first_run_at, new Date(T0).toISOString())
})

test('a tick that loses leadership midway stops and writes nothing', async (t) => {
  let leader = true
  const h = harness({
    vms: [dead('a'), dead('b')],
    extra: { isLeader: () => leader },
    refresh: () => ({ ok: false, code: 'timeout' }),
  })
  t.after(h.cleanup)
  const patched = []
  const orig = h.store.get.bind(h.store)
  h.store.get = (id) => {
    if (id === 'a') leader = false
    patched.push(id)
    return orig(id)
  }
  await h.judge.runNow()
  assert.equal(h.vm('b').lifecycle, undefined, 'b was not judged after the handover')
})

test('「开着但用不了」: a switched-on slot the scheduler cannot use is listed with how long', async (t) => {
  const h = harness({
    vms: [claude('a'), claude('b')],
    live: { a: { availability_state: 'unavailable', unavailable_reasons: ['credential_unavailable'] } },
  })
  t.after(h.cleanup)
  await h.judge.runNow()
  h.advance(3 * HOUR)
  const tick = await h.judge.runNow()
  assert.equal(tick.classes.unavailable, 1)
  assert.equal(tick.classes.healthy, 1)
  assert.equal(h.judge.unavailableSince().a, T0)
  assert.equal(h.vm('a').lifecycle, undefined, 'listed only, nothing changed')
  assert.deepEqual(slotAvailability({ id: 'x', schedule_hold: { reason: 'proxy_down' } }).reasons, ['proxy_down'])
  // Switched off by the operator is not 「开着但用不了」.
  const off = classifySlot(claude('c', { schedule_off: true }), {
    liveNode: { availability_state: 'unavailable', unavailable_reasons: ['disabled'] },
    now: T0,
  })
  assert.equal(off.class, 'healthy')
})
