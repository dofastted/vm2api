const assert = require('node:assert/strict')
const { test } = require('node:test')
const { plan, delayUntil } = require('./replay-plan.cjs')
const { build, fixture } = require('./sender.cjs')

test('three consecutive full minutes at 5000 RPM use one warmup', () => {
  const load = plan('minutes')
  assert.equal(load.count, 15100)
  for (let minute = 0; minute < 3; minute++) {
    const first = 100 + minute * 5000
    assert.equal(load.offset(first), 12000 + minute * 60000)
    assert.equal(load.offset(first + 4999), 12000 + (minute + 1) * 60000 - 12)
    assert.equal(load.hold(first), 2000)
  }
})

test('steady keeps the original three minutes and continues at full rate without a drain', () => {
  const load = plan('steady')
  const old = plan('minutes')
  assert.equal(load.count, 30100)
  for (let i = 0; i < load.count; i++) {
    assert.equal(load.offset(i), i < old.count ? old.offset(i) : 192000 + (i - old.count) * 12)
    assert.equal(load.hold(i), 2000)
    assert.equal(load.id(i), i)
  }
  assert.equal(load.offset(load.count), 372000)
})

test('ten dispatch windows have a single ramp and no drain gaps', () => {
  const load = plan('windows')
  assert.equal(load.count, 5100)
  for (let i = 100; i < load.count; i++) {
    assert.equal(load.offset(i), 12000 + (i - 100) * 12)
    assert.equal(load.id(i), i)
    assert.equal(load.hold(i), 2000)
  }
  assert.equal(load.offset(load.count), 72000)
})

test('immutable body slices match all five original payloads, headers and sessions', () => {
  for (const seed of [0, 95, 995, 5000, 7495]) {
    for (let i = seed; i < seed + 5; i++) {
      const { body, bytes, ...metadata } = build(i)
      const { payload, ...expected } = fixture(i)
      assert.deepEqual(metadata, expected)
      assert.equal(bytes, Buffer.byteLength(payload))
      assert.equal(Buffer.concat(body).toString(), payload)
    }
  }
})
test('original cadence and burst use distinct, deterministic schedules', () => {
  const long = plan('sustain')
  const burst = plan('burst')
  assert.equal(new Set(Array.from({length:long.count}, (_,i)=>long.id(i))).size, 7500)
  assert.equal(long.offset(2500), 300000)
  assert.equal(long.offset(7500), 900000)
  assert.equal(long.hold(5000), 300000)
  assert.equal(long.hold(5005), 240000)
  assert.equal(long.hold(5010), 180000)
  assert.equal(burst.offset(100), 12000)
  assert.equal(burst.offset(600) - burst.offset(100), 6000)
  assert.equal(burst.count, 600)
  assert.throws(() => plan('invalid'))
})

test('a fast monotonic clock cannot move a request into the preceding wall minute', () => {
  assert.equal(delayUntil(60000, 60100, 59999, 60101), 1)
  assert.equal(delayUntil(60000, 60100, 60001, 60099.6), 1)
  assert.equal(delayUntil(60000, 60100, 60000, 60100), 0)
  assert.equal(delayUntil(60000, 60100, 60010, 60110), 0)
})
