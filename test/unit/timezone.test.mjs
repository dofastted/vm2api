import { test } from 'node:test'
import assert from 'node:assert/strict'
import {
  DEFAULT_TIMEZONE,
  normalizeTimezone,
  US_TIMEZONES,
  validTimezone,
  zonedDayStartMs,
  zonedParts,
  zonedWallToMs,
} from '../../src/lib/core/timezone.mjs'

test('slot timezone preserves valid IANA zones outside America', () => {
  for (const timezone of ['Asia/Tokyo', 'Asia/Shanghai', 'Europe/London', 'UTC']) {
    assert.equal(normalizeTimezone(timezone), timezone)
  }
  assert.equal(normalizeTimezone(' Asia/Tokyo '), 'Asia/Tokyo')
})

test('case-insensitive names resolve to case-sensitive Linux TZ names', () => {
  assert.equal(validTimezone(' asia/tokyo '), 'Asia/Tokyo')
  assert.equal(normalizeTimezone('aSiA/tOKyo'), 'Asia/Tokyo')
  assert.equal(normalizeTimezone('america/los_angeles'), 'America/Los_Angeles')
})

test('timezone aliases resolve to valid named zones', () => {
  // ICU versions may retain a valid alias or resolve it to the primary name.
  for (const [input, names] of [
    ['us/pacific', ['US/Pacific', 'America/Los_Angeles']],
    ['etc/utc', ['Etc/UTC', 'UTC']],
  ]) {
    const timezone = validTimezone(input)
    assert.ok(names.includes(timezone), `${input} resolved to ${timezone}`)
    assert.equal(normalizeTimezone(timezone), timezone)
  }
})

test('slot timezone keeps existing US defaults and valid America zones', () => {
  for (const timezone of [...US_TIMEZONES, 'America/Toronto']) {
    assert.equal(normalizeTimezone(timezone), timezone)
  }
  assert.equal(normalizeTimezone(), 'America/Los_Angeles')
})

test('invalid zones and numeric offsets use the default instead of reaching TZ', () => {
  for (const timezone of [null, '', ' ', 'Asia/Not_A_Zone', 'America/Not_A_Zone', '+09:00', '-0800']) {
    assert.equal(validTimezone(timezone), '')
    assert.equal(normalizeTimezone(timezone), DEFAULT_TIMEZONE)
  }
})

test('zonedDayStartMs & zonedWallToMs handle America/Santiago 2026-09-06 skipped-midnight DST cleanly', () => {
  // In America/Santiago, 2026-09-06 00:00 does not exist: 03:59:59Z is 2026-09-05 23:59:59 (-04),
  // and 04:00:00Z jumps straight to 2026-09-06 01:00:00 (-03).
  const beforeJump = Date.parse('2026-09-06T03:30:00.000Z') // local 2026-09-05 23:30
  const sep5Start = zonedDayStartMs(beforeJump, 'America/Santiago', 0)
  const sep6Reset = zonedDayStartMs(beforeJump, 'America/Santiago', 1)
  assert.equal(sep5Start, Date.parse('2026-09-05T04:00:00.000Z'))
  assert.equal(sep6Reset, Date.parse('2026-09-06T04:00:00.000Z'))
  assert.ok(sep6Reset > beforeJump, 'reset_at must be strictly in the future before midnight spring-forward')

  const afterJump = Date.parse('2026-09-06T04:30:00.000Z') // local 2026-09-06 01:30
  const sep6Start = zonedDayStartMs(afterJump, 'America/Santiago', 0)
  const sep7Start = zonedDayStartMs(afterJump, 'America/Santiago', 1)
  assert.equal(sep6Start, Date.parse('2026-09-06T04:00:00.000Z'))
  assert.equal(sep7Start, Date.parse('2026-09-07T03:00:00.000Z'))
  assert.equal(sep7Start - sep6Start, 23 * 3_600_000)
  const startParts = zonedParts(sep6Start, 'America/Santiago')
  assert.deepEqual(
    { year: startParts.year, month: startParts.month, day: startParts.day },
    { year: 2026, month: 9, day: 6 },
    'start of 2026-09-06 must stay on local date 2026-09-06, never roll back to 2026-09-05 23:00',
  )

  // Fall-back ambiguous wall time resolves to the earliest occurrence (America/New_York 2026-11-01 01:30)
  const fallBack = zonedWallToMs({ year: 2026, month: 11, day: 1, hour: 1, minute: 30 }, 'America/New_York')
  assert.equal(fallBack, Date.parse('2026-11-01T05:30:00.000Z'))
})
