import { test } from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import {
  CLEAR_BY,
  applyClearHold,
  applyClearUnschedulable,
  applyHold,
  applyScheduleOff,
  applyUnschedulable,
  mapRestrictReasonCode,
  mapUnavailableReasonCode,
  migrateScheduleRecord,
  pickScheduleFields,
  projectTwoStateStatus,
  resolveSlotState,
  stateOfReason,
} from '../../src/lib/pool/schedule-state.mjs'
import { ErrorCode } from '../../src/lib/core/errors.mjs'

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../..')

/** Every reason literal the pool, the eligibility gates and the error policy emit. */
function emittedReasons() {
  const files = [
    'src/lib/pool/pool-scheduler.mjs',
    'src/lib/pool/schedule-eligibility.mjs',
    'src/lib/pool/availability.mjs',
    'src/lib/pool/upstream-error-policy.mjs',
    'src/lib/pool/account-quota.mjs',
  ]
  const codes = new Set()
  for (const file of files) {
    const text = fs.readFileSync(path.join(root, file), 'utf8')
    for (const match of text.matchAll(/reason: '([a-z0-9_]+)'/g)) codes.add(match[1])
    for (const match of text.matchAll(/markWait\('([a-z0-9_]+)'/g)) codes.add(match[1])
  }
  return [...codes].sort()
}

test('every emitted reason has exactly one row in the table', () => {
  const missing = emittedReasons().filter((code) => !stateOfReason(code))
  assert.deepEqual(missing, [], `add these reasons to schedule-state.mjs: ${missing.join(', ')}`)
})

test('risk-audit and request-level codes never change the slot state', () => {
  const stateless = [
    ErrorCode.DISTILL_BLOCKED,
    ErrorCode.REFUSAL_GUARD,
    ErrorCode.POLICY_BLOCKED,
    'content_filter_refusal',
    'content_policy_refusal',
    'usage_policy_refusal',
    ErrorCode.THIRD_PARTY_CLIENT,
    'invalid_request',
    'invalid_request_schema',
    'thinking_incompatible',
    'entitlement_required',
    'signature_repairable',
    'http_404',
    'wrap_connection_error',
    'worker_transport_failure',
    'worker_timeout',
    'slot_busy',
    'concurrency_limit',
    'model_cooldown',
    'runtime_missing',
    'pre_reset_generation',
    'pre_reset_started_at',
    'pre_reset_probed_at',
    'missing_reset_timing',
    'license_invalid',
    'crag_prompt_replace_empty_unsupported',
    'principal_identity_drift',
  ]
  for (const code of stateless) assert.equal(stateOfReason(code)?.state, 'on', code)
})

test('deterministic failures are 不可调度, self-healing ones are 受限', () => {
  for (const code of [
    'no_credential',
    'oauth_revoked',
    'oauth_invalid_grant',
    'oauth_no_refresh',
    'organization_disabled',
    'proxy_required',
    'proxy_desynced',
    'runtime_start_failed',
    'circuit_escalated',
  ]) {
    assert.equal(stateOfReason(code).state, 'unschedulable', code)
  }
  for (const code of [
    'quota_5h_header',
    'quota_7d_safety',
    'account_quota_exhausted',
    'rate_limited_unknown',
    'opus_rate_limited',
    'auth_cooldown',
    'permission_denied',
    'circuit_open',
    'provider_overloaded',
    'proxy_transport_failure',
    'node_offline',
    'kernel_faulted',
    'maintenance',
    'rest_period',
  ]) {
    const row = stateOfReason(code)
    assert.equal(row.state, 'restricted', code)
    assert.equal(row.scope, 'slot', code)
  }
  assert.deepEqual(
    { ...stateOfReason('gate_7d_draining'), text: undefined },
    { state: 'restricted', scope: 'new_session', soft: true, text: undefined },
  )
  assert.equal(stateOfReason('seats_full').soft, false)
  assert.equal(stateOfReason('sessions_full').scope, 'new_session')
  assert.deepEqual(stateOfReason('daily_session_limit'), {
    state: 'restricted',
    scope: 'new_session',
    soft: false,
    text: '今日新会话上限',
  })
})

test('mutators keep the legacy trio in step', () => {
  const vm = { id: 'vm-01', status: 'running', schedulable: true }
  applyUnschedulable(vm, 'organization_disabled', { status: 403 })
  assert.equal(vm.schedulable, false)
  assert.equal(vm.schedule_disabled_reason, 'organization_disabled')
  assert.equal(vm.schedule_manual, false)
  assert.equal(vm.status, 'running')

  applyHold(vm, 'proxy_cooldown', { tag: 'p1' })
  assert.equal(vm.schedule_disabled_reason, 'organization_disabled', 'a hold never renames 不可调度')
  applyClearHold(vm, 'proxy_cooldown', { tag: 'p2' })
  assert.ok(vm.schedule_hold, 'another proxy cannot lift this hold')
  applyClearHold(vm, 'proxy_cooldown', { tag: 'p1' })
  assert.equal(vm.schedule_hold, undefined)

  applyScheduleOff(vm, true)
  assert.equal(vm.schedule_manual, true)
  assert.equal(vm.schedule_disabled_reason, 'organization_disabled', '调度关 never renames 不可调度')
  assert.equal(vm.unschedulable.reason, 'organization_disabled')

  applyScheduleOff(vm, false)
  assert.equal(vm.schedulable, true, 'operator 调度开 clears 不可调度 too')
  assert.equal(vm.unschedulable, undefined)
})

test('only operator actions clear 不可调度', () => {
  const vm = { schedulable: true }
  applyUnschedulable(vm, 'oauth_revoked')
  assert.throws(() => applyClearUnschedulable(vm, { by: 'refresh' }), /not allowed/)
  assert.throws(() => applyClearUnschedulable(vm, { by: 'probe' }), /not allowed/)
  applyClearUnschedulable(vm, { by: 'credential_present' })
  assert.equal(vm.unschedulable.reason, 'oauth_revoked', 'a ticket on disk only lifts a no-ticket park')
  for (const by of CLEAR_BY.filter((name) => name !== 'credential_present')) {
    const copy = structuredClone(vm)
    applyClearUnschedulable(copy, { by })
    assert.equal(copy.schedulable, true, by)
  }
  const empty = { schedulable: true }
  applyUnschedulable(empty, 'no_credential')
  applyClearUnschedulable(empty, { by: 'credential_present' })
  assert.equal(empty.schedulable, true)
  assert.throws(() => applyUnschedulable({}, 'quota_5h_header'), /not an unschedulable reason/)
})

test('migration maps every legacy reason and is idempotent', () => {
  const cases = [
    [{ schedulable: false, schedule_manual: true, schedule_disabled_reason: 'disabled' }, 'off', null],
    [{ schedulable: false, schedule_disabled_reason: 'disabled' }, 'off', null],
    [{ schedulable: false, schedule_disabled_reason: 'stopped' }, 'off', null],
    [{ schedulable: false, schedule_manual: true, schedule_disabled_reason: 'oauth_cleared' }, 'off', null],
    [{ schedulable: false, schedule_disabled_reason: 'oauth_revoked' }, 'unschedulable', 'oauth_revoked'],
    [{ schedulable: false, schedule_disabled_reason: 'no_credential' }, 'unschedulable', 'no_credential'],
    [{ schedulable: false, schedule_disabled_reason: 'proxy_desynced' }, 'unschedulable', 'proxy_desynced'],
    [
      { schedulable: false, schedule_disabled_reason: 'slot SOCKS5 proxy is required' },
      'unschedulable',
      'proxy_required',
    ],
    [
      { schedulable: false, schedule_disabled_reason: 'docker: container exited (137)' },
      'unschedulable',
      'runtime_start_failed',
    ],
    [{ schedulable: false, schedule_disabled_reason: 'kernel_update' }, 'hold', 'maintenance'],
    [{ schedulable: false, schedule_disabled_reason: 'proxy_edit_worker_reload' }, 'hold', 'maintenance'],
    [{ schedulable: false, schedule_disabled_reason: 'egress_down|proxy=p9' }, 'hold', 'proxy_cooldown'],
    [{ schedulable: false, schedule_disabled_reason: 'quota_5h_header' }, 'on', null],
    [{ schedulable: false, schedule_disabled_reason: 'quota_refresh_failed' }, 'on', null],
    [{ schedulable: false, schedule_disabled_reason: 'something new' }, 'unschedulable', 'legacy_unknown'],
  ]
  for (const [record, state, reason] of cases) {
    const vm = { id: 'vm-x', ...record }
    assert.equal(migrateScheduleRecord(vm), true, JSON.stringify(record))
    const got = vm.schedule_off ? 'off' : vm.unschedulable ? 'unschedulable' : vm.schedule_hold ? 'hold' : 'on'
    assert.equal(got, state, JSON.stringify(record))
    assert.equal(vm.unschedulable?.reason || vm.schedule_hold?.reason || null, reason, JSON.stringify(record))
    assert.equal(vm.schedulable, state === 'on', JSON.stringify(record))
    assert.equal(migrateScheduleRecord(vm), false, 'second run is a no-op')
  }
  assert.equal(migrateScheduleRecord({ schedulable: true }), false)
  assert.deepEqual(
    pickScheduleFields({ schedulable: false, schedule_disabled_reason: 'oauth_revoked' }).unschedulable.reason,
    'oauth_revoked',
  )
})

test('resolveSlotState: unschedulable > off > restricted > on', () => {
  const now = 1_000_000
  const offAndBroken = { schedulable: false }
  applyUnschedulable(offAndBroken, 'organization_disabled')
  applyScheduleOff(offAndBroken, true)
  const off = resolveSlotState({ vm: offAndBroken, now })
  assert.equal(off.schedule_state, 'unschedulable', 'a dead slot must not hide under 调度关')
  assert.equal(off.unschedulable_reason, 'organization_disabled')
  assert.equal(offAndBroken.schedule_disabled_reason, 'organization_disabled')

  // Operator turned it off first, then the grant died.
  const offThenRevoked = { schedulable: true }
  applyScheduleOff(offThenRevoked, true, { reason: 'seat-exp-20261118' })
  assert.equal(resolveSlotState({ vm: offThenRevoked, now }).schedule_state, 'off')
  applyUnschedulable(offThenRevoked, 'oauth_revoked', { refresh_error: 'oauth_revoked' })
  const revoked = resolveSlotState({ vm: offThenRevoked, now })
  assert.equal(revoked.schedule_state, 'unschedulable')
  assert.equal(revoked.unschedulable_text, '凭证吊销')
  assert.equal(offThenRevoked.schedule_disabled_reason, 'oauth_revoked')
  assert.equal(offThenRevoked.schedule_off, true, 'operator intent is kept')

  const broken = { schedulable: true }
  applyUnschedulable(broken, 'organization_disabled', { status: 403 })
  const bad = resolveSlotState({ vm: broken, availability: { key: 'quota', reason: 'quota_5h_header' }, now })
  assert.equal(bad.schedule_state, 'unschedulable')
  assert.equal(bad.unschedulable_text, '组织禁用')
  assert.deepEqual(bad.unschedulable_detail, { status: 403 })

  const quota = resolveSlotState({
    vm: { schedulable: true },
    availability: { key: 'quota', reason: 'quota_5h_header', until: now + 60_000 },
    circuit: { state: 'open', open_until: now + 5_000 },
    seats: { used: 4, max: 4 },
    now,
  })
  assert.equal(quota.restriction_reason, 'quota_5h_header', 'quota outranks circuit and seats')
  assert.equal(quota.restriction_scope, 'slot')

  const circuit = resolveSlotState({
    vm: { schedulable: true },
    availability: { key: 'ok' },
    circuit: { state: 'open', open_until: now + 5_000 },
    seats: { used: 4, max: 4 },
    now,
  })
  assert.equal(circuit.restriction_reason, 'circuit_open')
  assert.equal(circuit.restriction_text, '熔断中')

  const drain = resolveSlotState({
    vm: { schedulable: true },
    availability: { key: 'drain', reason: 'gate_7d_draining' },
    seats: { used: 4, max: 4 },
    now,
  })
  assert.equal(drain.restriction_reason, 'gate_7d_draining')
  assert.equal(drain.restriction_scope, 'new_session')
  assert.equal(drain.restriction_soft, true)

  const seats = resolveSlotState({ vm: { schedulable: true }, availability: { key: 'ok' }, seats: { used: 4, max: 4 } })
  assert.equal(seats.schedule_state, 'restricted')
  assert.equal(seats.restriction_reason, 'seats_full')
  assert.equal(seats.restriction_scope, 'new_session')
  assert.equal(seats.restriction_soft, false)

  const sessions = resolveSlotState({ vm: { schedulable: true }, sessions: { active: 3, max: 3 } })
  assert.equal(sessions.restriction_reason, 'sessions_full')
  assert.equal(resolveSlotState({ vm: { schedulable: true }, sessions: { active: 3, max: 0 } }).schedule_state, 'on')

  const resetMs = now + 12 * 3600_000
  const daily = resolveSlotState({
    vm: { schedulable: true },
    dailySessions: { blocked: true, used: 20, limit: 20, reset_at_ms: resetMs },
    now,
  })
  assert.equal(daily.schedule_state, 'restricted')
  assert.equal(daily.restriction_reason, 'daily_session_limit')
  assert.equal(daily.restriction_text, '今日新会话上限')
  assert.equal(daily.restriction_scope, 'new_session')
  assert.equal(daily.restriction_soft, false)
  assert.equal(daily.restriction_until, resetMs)

  // Higher-precedence states outrank dailySessions; unlimited/unblocked stays on
  assert.equal(
    resolveSlotState({
      vm: { schedulable: true },
      dailySessions: { blocked: false, used: 5, limit: 0, reset_at_ms: resetMs },
      now,
    }).schedule_state,
    'on',
  )
  assert.equal(
    resolveSlotState({
      vm: { schedulable: true },
      availability: { key: 'quota', reason: 'quota_5h_header', until: now + 60_000 },
      dailySessions: { blocked: true, used: 20, limit: 20, reset_at_ms: resetMs },
      now,
    }).restriction_reason,
    'quota_5h_header',
  )
  assert.equal(
    resolveSlotState({
      vm: { schedulable: true },
      sessions: { active: 3, max: 3 },
      dailySessions: { blocked: true, used: 20, limit: 20, reset_at_ms: resetMs },
      now,
    }).restriction_reason,
    'sessions_full',
  )

  const held = { schedulable: true }
  applyHold(held, 'maintenance', { tag: 'kernel_update' })
  assert.equal(resolveSlotState({ vm: held, availability: { key: 'off' } }).restriction_text, '维护中')

  const dead = resolveSlotState({ vm: { schedulable: true }, availability: { key: 'bad', reason: 'oauth_revoked' } })
  assert.equal(dead.schedule_state, 'unschedulable')
  assert.equal(dead.unschedulable_reason, 'oauth_revoked')
  assert.equal(resolveSlotState({ vm: { schedulable: true }, availability: { key: 'ok' } }).schedule_state, 'on')
})

test('resolveSlotState paints a spent kernel-recovery budget as 受限 · 内核故障', () => {
  const now = Date.now()
  const fault = resolveSlotState({
    vm: { schedulable: true, status: 'running' },
    availability: { key: 'ok', accept: true },
    kernelFaulted: true,
    now,
  })
  assert.equal(fault.schedule_state, 'restricted')
  assert.equal(fault.restriction_reason, 'kernel_faulted')
  assert.equal(fault.restriction_text, '内核故障')
  assert.equal(fault.restriction_until, null, 'no wall-clock promise: the watchdog clears it by itself')
  // Stronger verdicts keep their own reason.
  const revoked = resolveSlotState({
    vm: { schedulable: true, status: 'running', unschedulable: { reason: 'oauth_revoked', detail: null, at: now } },
    availability: { key: 'ok' },
    kernelFaulted: true,
    now,
  })
  assert.equal(revoked.schedule_state, 'unschedulable')
  assert.equal(revoked.unschedulable_reason, 'oauth_revoked')
  const off = resolveSlotState({
    vm: { schedulable: true, status: 'running', schedule_off: true },
    availability: { key: 'ok' },
    kernelFaulted: true,
    now,
  })
  assert.equal(off.schedule_state, 'off', 'operator intent is kept; the fault only matters while scheduling')
  // Seats still outrank the fault in the new_session band.
  const seats = resolveSlotState({
    vm: { schedulable: true, status: 'running' },
    availability: { key: 'ok' },
    kernelFaulted: true,
    seats: { used: 4, max: 4 },
    now,
  })
  assert.equal(seats.schedule_state, 'restricted')
  assert.equal(
    seats.restriction_reason,
    'kernel_faulted',
    'the kernel fault is the stronger verdict: seated or not, the CLI is down',
  )
})

test('resolveSlotState does not call a down slot 调度开', () => {
  const stopped = resolveSlotState({
    vm: { schedulable: true, status: 'stopped' },
    availability: { key: 'ok' },
  })
  assert.equal(stopped.schedule_state, 'unschedulable')
  assert.equal(stopped.unschedulable_reason, 'vm_stopped')
  assert.equal(stopped.unschedulable_text, '已关机')
  const cooled = resolveSlotState({
    vm: { schedulable: true, status: 'dead' },
    availability: { key: 'quota', reason: 'quota_5h_header', until: Date.now() + 60_000 },
  })
  assert.equal(cooled.schedule_state, 'unschedulable')
  assert.equal(cooled.unschedulable_reason, 'vm_dead')
  assert.equal(
    resolveSlotState({ vm: { schedulable: true, status: 'paused' }, availability: { key: 'ok' } }).schedule_state,
    'on',
  )
  assert.equal(resolveSlotState({ vm: { schedule_off: true, status: 'stopped' } }).schedule_state, 'off')
})

test('resolveSlotState reads records written before the migration', () => {
  assert.equal(
    resolveSlotState({ vm: { schedulable: false, schedule_disabled_reason: 'oauth_revoked' } }).schedule_state,
    'unschedulable',
  )
  assert.equal(
    resolveSlotState({ vm: { schedulable: false, schedule_manual: true, schedule_disabled_reason: 'disabled' } })
      .schedule_state,
    'off',
  )
  const leftover = resolveSlotState({
    vm: { schedulable: false, schedule_disabled_reason: 'quota_5h_header' },
    availability: { key: 'quota', reason: 'quota_5h_header' },
  })
  assert.equal(leftover.schedule_state, 'restricted')
})

test('host memory pressure stays on the host, not on each slot', async (t) => {
  const { installHostMemoryPressure } = await import('../../src/lib/cluster/host-memory-pressure.mjs')
  installHostMemoryPressure({ levelForVm: () => 'critical', snapshot: () => [] })
  t.after(() => installHostMemoryPressure(null))
  // Admission already filters by host memory in pool-scheduler; the slot row must not inherit it.
  assert.equal(resolveSlotState({ vm: { schedulable: true } }).schedule_state, 'on')
  assert.equal(resolveSlotState({ vm: { schedulable: true, node_id: 'node-a' } }).schedule_state, 'on')
})

test('a proxy hold left by a proxy the slot no longer uses says so (#1395)', () => {
  const held = (tag, proxyId, message = 'proxy_probe_failed:proxy_auth_failed') => ({
    id: 'vm-01',
    status: 'running',
    schedulable: false,
    proxy: proxyId ? { id: proxyId } : null,
    schedule_hold: { reason: 'proxy_cooldown', detail: { tag, message }, at: '2026-11-20T00:00:00.000Z' },
  })
  const textOf = (vm) => resolveSlotState({ vm, availability: { key: 'off' } }).restriction_text

  // Re-binding and a probe each reconcile an automatic hold away, so a tag that
  // is not the current exit means no automatic path will lift this one: a manual
  // disable, or a message the reconcile does not recognise. Blaming "代理异常"
  // there points the operator at an exit that is fine.
  assert.equal(textOf(held('px-old', 'px-new', 'proxy_manually_disabled')), '历史代理遗留')
  assert.equal(textOf(held('px-old', 'px-new', 'something_else')), '历史代理遗留')

  // The current exit, an untagged legacy hold, and a slot with no exit are all
  // still just a proxy fault.
  assert.equal(textOf(held('px-new', 'px-new')), '代理异常')
  assert.equal(textOf(held('', 'px-new')), '代理异常')
  assert.equal(textOf(held('px-old', null)), '代理异常')

  // Another subsystem's hold is untouched.
  const maint = held('px-old', 'px-new')
  maint.schedule_hold.reason = 'maintenance'
  assert.equal(textOf(maint), '维护中')
})

test('applyScheduleOff(false) and applyClearUnschedulable clear pending auto_stop', () => {
  const vm1 = {
    id: 'vm-as-1',
    status: 'paused',
    unschedulable: { reason: 'oauth_revoked', at: '2026-12-06T00:00:00.000Z' },
    auto_stop: {
      state: 'pending',
      reason: 'oauth_revoked',
      detected_at: '2026-12-06T00:00:00.000Z',
      due_at: '2026-12-06T01:00:00.000Z',
    },
  }
  applyClearUnschedulable(vm1, { by: 'credential_import' })
  assert.equal(vm1.unschedulable, undefined)
  assert.equal(vm1.auto_stop, undefined)

  const vm2 = {
    id: 'vm-as-2',
    status: 'paused',
    schedule_off: true,
    unschedulable: { reason: 'organization_disabled', at: '2026-12-06T00:00:00.000Z' },
    auto_stop: {
      state: 'pending',
      reason: 'organization_disabled',
      detected_at: '2026-12-06T00:00:00.000Z',
      due_at: '2026-12-06T01:00:00.000Z',
    },
  }
  applyScheduleOff(vm2, false)
  assert.equal(vm2.auto_stop, undefined)

  // Completed auto_stop audit metadata is preserved when clearing unschedulable
  const vm3 = {
    id: 'vm-as-3',
    status: 'stopped',
    unschedulable: { reason: 'oauth_revoked', at: '2026-12-06T00:00:00.000Z' },
    auto_stop: {
      state: 'completed',
      reason: 'oauth_revoked',
      detected_at: '2026-12-06T00:00:00.000Z',
      due_at: '2026-12-06T01:00:00.000Z',
      stopped_at: '2026-12-06T01:00:05.000Z',
    },
  }
  applyClearUnschedulable(vm3, { by: 'operator' })
  assert.equal(vm3.auto_stop?.state, 'completed')
})

test('projectTwoStateStatus projects canonical 2-state availability + restricted overlay and transitional schedule_state', () => {
  // 1. Unrestricted available slot
  const clean = projectTwoStateStatus({ triad: { schedule_state: 'on' }, liveNode: null })
  assert.deepEqual(clean, {
    availability_state: 'available',
    restricted: false,
    restrict_reasons: [],
    unavailable_reasons: [],
    schedule_state: 'on',
  })

  // 2. Restricted available slot (local daily_session_limit + Rust quota_gate_reached) keeps transitional schedule_state='on'
  const restricted = projectTwoStateStatus({
    triad: {
      schedule_state: 'restricted',
      restriction_reason: 'daily_session_limit',
      restriction_scope: 'new_session',
    },
    liveNode: {
      availability_state: 'available',
      restricted: true,
      restrict_reasons: ['quota_gate_reached'],
      unavailable_reasons: [],
    },
  })
  assert.equal(restricted.availability_state, 'available')
  assert.equal(restricted.restricted, true)
  assert.equal(restricted.schedule_state, 'on')
  assert.deepEqual(restricted.restrict_reasons.sort(), ['new_sessions_blocked', 'quota_gate_reached'])
  assert.deepEqual(restricted.unavailable_reasons, [])

  // 3. Operator off & deterministic unschedulable map to availability_state='unavailable'
  const off = projectTwoStateStatus({ triad: { schedule_state: 'off' } })
  assert.equal(off.availability_state, 'unavailable')
  assert.equal(off.restricted, false)
  assert.equal(off.schedule_state, 'off')
  assert.deepEqual(off.unavailable_reasons, ['disabled'])

  const revoked = projectTwoStateStatus({
    triad: { schedule_state: 'unschedulable', unschedulable_reason: 'oauth_revoked' },
  })
  assert.equal(revoked.availability_state, 'unavailable')
  assert.equal(revoked.restricted, false)
  assert.equal(revoked.schedule_state, 'unschedulable')
  assert.deepEqual(revoked.unavailable_reasons, ['auth_dead'])

  assert.equal(mapRestrictReasonCode('rest_period'), 'active_hours_rest')
  assert.equal(mapRestrictReasonCode('quota_5h_header'), 'quota_gate_reached')
  assert.equal(mapUnavailableReasonCode('organization_disabled'), 'permanent_ban')
  assert.equal(mapUnavailableReasonCode('proxy_required'), 'proxy_not_ready')
})

test('a suspected Claude ban under recheck keeps its own reason, apart from a confirmed ban', () => {
  const suspected = projectTwoStateStatus({
    triad: { schedule_state: 'on' },
    liveNode: { availability_state: 'unavailable', unavailable_reasons: ['ban_suspected'] },
  })
  assert.equal(suspected.availability_state, 'unavailable')
  assert.deepEqual(suspected.unavailable_reasons, ['ban_suspected'])
  assert.equal(mapUnavailableReasonCode('ban_suspected'), 'ban_suspected')
  assert.equal(mapUnavailableReasonCode('node_cooldown:ban_suspected'), 'ban_suspected')
  assert.equal(mapUnavailableReasonCode('permanent_ban'), 'permanent_ban')
})
