import test from 'node:test'
import assert from 'node:assert/strict'
import { attributeGeminiSaturation, attributeSaturation } from '../../src/lib/pool/saturation.mjs'
import { mapRestrictReasonCode, projectTwoStateStatus } from '../../src/lib/pool/schedule-state.mjs'

const node = (overrides = {}) => ({
  active_sessions: 1,
  max_sessions: 8,
  in_flight: 8,
  max_concurrency: 8,
  ...overrides,
})

test('attributeSaturation renames only proven concurrency saturation', () => {
  assert.deepEqual(attributeSaturation(['seats_full'], node()), ['concurrency_full'])
  assert.deepEqual(attributeSaturation(['rate_limited_429', 'seats_full'], node()), [
    'rate_limited_429',
    'concurrency_full',
  ])
})

test('attributeSaturation keeps seats_full when the evidence is incomplete', () => {
  const cases = [
    node({ active_sessions: 8 }), // seat book full
    node({ max_sessions: undefined }), // seat book cap unknown
    node({ active_sessions: undefined }), // seat book usage unknown
    node({ in_flight: 2 }), // below the concurrency cap
    node({ in_flight: undefined, max_concurrency: undefined }), // concurrency unknown
    node({ active_primary_sessions: 2, max_primary_sessions: 2 }), // family-mode cap reached
  ]
  for (const n of cases) assert.deepEqual(attributeSaturation(['seats_full'], n), ['seats_full'])
})

test('attributeSaturation leaves other reasons and bad input alone', () => {
  assert.deepEqual(attributeSaturation(['rate_limited_429'], node()), ['rate_limited_429'])
  assert.deepEqual(attributeSaturation(['seats_full'], null), ['seats_full'])
  assert.deepEqual(attributeSaturation(null, node()), [])
  assert.deepEqual(attributeSaturation(undefined, undefined), [])
  const reasons = ['seats_full']
  attributeSaturation(reasons, node())
  assert.deepEqual(reasons, ['seats_full'], 'input array is not mutated')
})

test('attributeGeminiSaturation replaces the kernel code and never emits both', () => {
  assert.deepEqual(attributeGeminiSaturation(['seats_full'], { inflight: 1, maxConcurrency: 1 }), [
    'concurrency_full',
  ])
  assert.deepEqual(
    attributeGeminiSaturation(['seats_full', 'rate_limited_429'], { inflight: 3, maxConcurrency: 3 }),
    ['concurrency_full', 'rate_limited_429'],
  )
  assert.deepEqual(attributeGeminiSaturation([], { inflight: 1, maxConcurrency: 1 }), ['concurrency_full'])
})

test('attributeGeminiSaturation leaves reasons alone below the cap or without numbers', () => {
  assert.deepEqual(attributeGeminiSaturation(['seats_full'], { inflight: 0, maxConcurrency: 1 }), ['seats_full'])
  assert.deepEqual(attributeGeminiSaturation(['seats_full'], { inflight: null, maxConcurrency: 1 }), ['seats_full'])
  assert.deepEqual(attributeGeminiSaturation(['seats_full'], {}), ['seats_full'])
  assert.deepEqual(attributeGeminiSaturation(undefined, { inflight: 1, maxConcurrency: 1 }), ['concurrency_full'])
})

test('projectTwoStateStatus names concurrency on the VM list and detail projection', () => {
  const state = projectTwoStateStatus({
    triad: { schedule_state: 'on' },
    liveNode: { availability_state: 'available', restricted: true, restrict_reasons: ['seats_full'], ...node() },
  })
  assert.equal(state.availability_state, 'available')
  assert.equal(state.restricted, true)
  assert.deepEqual(state.restrict_reasons, ['concurrency_full'])
})

test('projectTwoStateStatus keeps a local seat-book restriction', () => {
  const state = projectTwoStateStatus({
    triad: { schedule_state: 'restricted', restriction_reason: 'seats_full', restriction_scope: 'new_session' },
    liveNode: { availability_state: 'available', restricted: false, restrict_reasons: [], ...node({ active_sessions: 8 }) },
  })
  assert.deepEqual(state.restrict_reasons, ['seats_full'])
})

test('attributeSaturation never rewrites a split snapshot (post-split kernel codes)', () => {
  // 调度器饱和拆分后内核已逐条报因；此时同报的 seats_full 是真实席位簿满，
  // 不许再被改写成 concurrency_full（否则出现两条 concurrency_full）。
  const split = ['concurrency_full', 'seats_full']
  assert.deepEqual(attributeSaturation(split, node()), ['concurrency_full', 'seats_full'])
  assert.deepEqual(attributeSaturation(['kernel_busy'], node()), ['kernel_busy'])
  assert.deepEqual(attributeSaturation(['rpm_full', 'seats_full'], node()), ['rpm_full', 'seats_full'])
  assert.deepEqual(attributeSaturation(['sessions_full', 'seats_full'], node()), [
    'sessions_full',
    'seats_full',
  ])
})

test('mapRestrictReasonCode passes split codes through untouched', () => {
  // 直接调映射函数验证新码不被折叠
  assert.equal(mapRestrictReasonCode('kernel_busy'), 'kernel_busy')
  assert.equal(mapRestrictReasonCode('rpm_full'), 'rpm_full')
  assert.equal(mapRestrictReasonCode('sessions_full'), 'sessions_full', 'split code keeps its own identity')
  assert.equal(mapRestrictReasonCode('concurrency_full'), 'concurrency_full')
})

test('attributeGeminiSaturation stays idempotent on split snapshots', () => {
  // codex review 实锤：split 快照含 concurrency_full 时不得再追加第二条同码
  assert.deepEqual(
    attributeGeminiSaturation(['concurrency_full'], { inflight: 2, maxConcurrency: 2 }),
    ['concurrency_full']
  )
  assert.deepEqual(
    attributeGeminiSaturation(['concurrency_full', 'kernel_busy'], { inflight: 2, maxConcurrency: 2 }),
    ['concurrency_full', 'kernel_busy']
  )
  // seats_full 同报时仍替换（两码不同时出现的老契约保持）
  assert.deepEqual(
    attributeGeminiSaturation(['seats_full'], { inflight: 2, maxConcurrency: 2 }),
    ['concurrency_full']
  )
  // 空列表并发满仍照旧追加
  assert.deepEqual(
    attributeGeminiSaturation([], { inflight: 2, maxConcurrency: 2 }),
    ['concurrency_full']
  )
})
