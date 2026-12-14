import test from 'node:test'
import assert from 'node:assert/strict'
import { resolveMemberTwoState } from '../../src/lib/admin/scheduler-pools-routes.mjs'

// The kernel reports one seats_full for every kind of saturation. The panel
// projection may only rename it when the node itself proves it: in-flight
// requests at the cap the kernel enforces, with the seat book and the
// primary-session book both below theirs. Anything else stays seats_full.

const live = (overrides = {}) => ({
  availability_state: 'available',
  restricted: true,
  restrict_reasons: ['seats_full'],
  unavailable_reasons: [],
  active_sessions: 1,
  max_sessions: 8,
  in_flight: 8,
  max_concurrency: 8,
  ...overrides,
})

test('live node: concurrency saturated with an open seat book reads concurrency_full', () => {
  const state = resolveMemberTwoState({ liveNode: live(), inflight: 8, maxConcurrency: 8 })
  assert.deepEqual(state.restrict_reasons, ['concurrency_full'])
  assert.equal(state.restricted, true)
})

test('live node: a full seat book keeps seats_full', () => {
  const state = resolveMemberTwoState({
    liveNode: live({ active_sessions: 8 }),
    inflight: 8,
    maxConcurrency: 8,
  })
  assert.deepEqual(state.restrict_reasons, ['seats_full'])
})

test('live node: saturation we cannot attribute keeps seats_full', () => {
  const state = resolveMemberTwoState({ liveNode: live({ in_flight: 2 }), inflight: 8, maxConcurrency: 8 })
  assert.deepEqual(state.restrict_reasons, ['seats_full'])
})

test('live node: the kernel effective numbers win over the plain snapshot fields', () => {
  const notSaturated = resolveMemberTwoState({
    liveNode: live({ effective_in_flight: 3, effective_max_concurrency: 8 }),
    inflight: 8,
    maxConcurrency: 8,
  })
  assert.deepEqual(notSaturated.restrict_reasons, ['seats_full'])
  const saturated = resolveMemberTwoState({
    liveNode: live({ in_flight: 2, effective_in_flight: 4, effective_max_concurrency: 4 }),
    inflight: 2,
    maxConcurrency: 8,
  })
  assert.deepEqual(saturated.restrict_reasons, ['concurrency_full'])
})

test('live node: an unknown seat book keeps seats_full', () => {
  for (const overrides of [{ max_sessions: undefined }, { active_sessions: undefined }, { max_sessions: 0 }]) {
    const state = resolveMemberTwoState({ liveNode: live(overrides), inflight: 8, maxConcurrency: 8 })
    assert.deepEqual(state.restrict_reasons, ['seats_full'])
  }
})

test('live node: a reached primary-session cap keeps seats_full', () => {
  const state = resolveMemberTwoState({
    liveNode: live({ active_primary_sessions: 2, max_primary_sessions: 2 }),
    inflight: 8,
    maxConcurrency: 8,
  })
  assert.deepEqual(state.restrict_reasons, ['seats_full'])
})

test('live node: an open primary-session book does not block the rename', () => {
  const state = resolveMemberTwoState({
    liveNode: live({ active_primary_sessions: 1, max_primary_sessions: 2 }),
    inflight: 8,
    maxConcurrency: 8,
  })
  assert.deepEqual(state.restrict_reasons, ['concurrency_full'])
})

test('live node: without kernel concurrency numbers the caller values are not trusted', () => {
  const state = resolveMemberTwoState({
    liveNode: live({ in_flight: undefined, max_concurrency: undefined }),
    inflight: 8,
    maxConcurrency: 8,
  })
  assert.deepEqual(state.restrict_reasons, ['seats_full'])
})

test('live node: reasons without seats_full are passed through untouched', () => {
  const state = resolveMemberTwoState({
    liveNode: live({ restrict_reasons: ['rate_limited_429'] }),
    inflight: 8,
    maxConcurrency: 8,
  })
  assert.deepEqual(state.restrict_reasons, ['rate_limited_429'])
})

test('live node: unavailable members report no restrict reasons', () => {
  const state = resolveMemberTwoState({
    liveNode: live({ availability_state: 'unavailable', unavailable_reasons: ['auth_dead'] }),
    inflight: 0,
    maxConcurrency: 8,
  })
  assert.deepEqual(state.restrict_reasons, [])
  assert.deepEqual(state.unavailable_reasons, ['auth_dead'])
})

test('fallback path: concurrency saturation reads concurrency_full', () => {
  const state = resolveMemberTwoState({
    liveNode: null,
    schedulable: true,
    penalty: null,
    inflight: 8,
    maxConcurrency: 8,
  })
  assert.deepEqual(state.restrict_reasons, ['concurrency_full'])
})
