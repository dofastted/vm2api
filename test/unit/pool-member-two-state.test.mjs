import test from 'node:test'
import assert from 'node:assert/strict'
import { resolveMemberTwoState } from '../../src/lib/admin/scheduler-pools-routes.mjs'

// The kernel reports one seats_full for every kind of saturation. The panel
// projection may only rename it when the seat book is visibly not full and
// in-flight requests are at the concurrency cap.

const live = (overrides = {}) => ({
  availability_state: 'available',
  restricted: true,
  restrict_reasons: ['seats_full'],
  unavailable_reasons: [],
  active_sessions: 1,
  max_sessions: 8,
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
  const state = resolveMemberTwoState({ liveNode: live(), inflight: 2, maxConcurrency: 8 })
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
