import test from 'node:test'
import assert from 'node:assert/strict'
import {
  mapRestrictReasonCode,
  resolveSlotState,
  stateOfReason,
} from '../../src/lib/pool/schedule-state.mjs'

// Pool view used to label "in-flight requests hit the concurrency cap" as
// seats_full, so a slot at 1 session could show 席位满. It now reports
// concurrency_full; the seat-book condition keeps its own code.

test('concurrency_full survives reason mapping', () => {
  assert.equal(mapRestrictReasonCode('concurrency_full'), 'concurrency_full')
  assert.equal(mapRestrictReasonCode(' CONCURRENCY_FULL '), 'concurrency_full')
})

test('concurrency_full has its own panel text and is not a seat-book state', () => {
  const row = stateOfReason('concurrency_full')
  assert.equal(row?.state, 'restricted')
  assert.equal(row?.text, '同时请求数已满')
  // Saturated concurrency blocks any new request, not only new sessions.
  assert.equal(row?.scope, 'slot')
  assert.equal(stateOfReason('seats_full')?.scope, 'new_session')
  assert.notEqual(stateOfReason('seats_full')?.text, row?.text)
})

test('seats_full still maps to itself and stays a new-session restriction', () => {
  assert.equal(mapRestrictReasonCode('seats_full'), 'seats_full')
  // Saturation split: sessions_full is its own code (对话窗口满), no longer folded
  // into seats_full — the two name different books.
  assert.equal(mapRestrictReasonCode('sessions_full'), 'sessions_full')
  const state = resolveSlotState({
    vm: { schedulable: true, status: 'running' },
    seats: { used: 4, max: 4 },
  })
  assert.equal(state.restricted, true)
  assert.deepEqual(state.restrict_reasons, ['seats_full'])
  assert.equal(state.restriction_scope, 'new_session')
})

test('a nearly empty seat book is not restricted', () => {
  const state = resolveSlotState({
    vm: { schedulable: true, status: 'running' },
    seats: { used: 1, max: 8 },
  })
  assert.equal(state.restricted, false)
  assert.deepEqual(state.restrict_reasons, [])
})
