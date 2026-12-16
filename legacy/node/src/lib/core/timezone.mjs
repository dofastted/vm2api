/** Shared timezone validation for slot startup and workstation fingerprints. */
export const US_TIMEZONES = Object.freeze([
  'America/New_York',
  'America/Chicago',
  'America/Denver',
  'America/Los_Angeles',
])
export const DEFAULT_TIMEZONE = 'America/Los_Angeles'

// Building an Intl.DateTimeFormat costs tens of microseconds and the scheduler telemetry and panel views
// validate the same handful of zones for every slot several times a second. Results never change for a
// given input, so they are memoized; the cap only guards against unbounded junk input.
const validTimezoneCache = new Map()
const VALID_TIMEZONE_CACHE_MAX = 512

export function validTimezone(value) {
  const timezone = String(value || '').trim()
  // Intl also accepts numeric offsets on newer Node versions; TZ needs a named zone.
  if (!timezone || /^[+-]/.test(timezone)) return ''
  const hit = validTimezoneCache.get(timezone)
  if (hit !== undefined) return hit
  let resolved = ''
  try {
    // Intl accepts case-insensitive input; Linux TZ paths are case-sensitive.
    resolved = new Intl.DateTimeFormat('en-US', { timeZone: timezone }).resolvedOptions().timeZone
  } catch {
    resolved = ''
  }
  if (validTimezoneCache.size >= VALID_TIMEZONE_CACHE_MAX) validTimezoneCache.clear()
  validTimezoneCache.set(timezone, resolved)
  return resolved
}

export function normalizeTimezone(value) {
  return validTimezone(value) || DEFAULT_TIMEZONE
}

/** Panel/report tz from the browser: any IANA zone, unknown → UTC (never the slot default). */
export function reportTimezone(value) {
  return validTimezone(value) || 'UTC'
}

const partsFormatters = new Map()

/** Wall-clock parts of `ms` in `timeZone`. */
export function zonedParts(ms, timeZone) {
  let fmt = partsFormatters.get(timeZone)
  if (!fmt) {
    fmt = new Intl.DateTimeFormat('en-US', {
      timeZone,
      hourCycle: 'h23',
      year: 'numeric',
      month: 'numeric',
      day: 'numeric',
      hour: 'numeric',
      minute: 'numeric',
      second: 'numeric',
    })
    partsFormatters.set(timeZone, fmt)
  }
  const out = {}
  for (const part of fmt.formatToParts(new Date(ms))) if (part.type !== 'literal') out[part.type] = Number(part.value)
  return out
}

function seenWallMs(ms, timeZone) {
  const seen = zonedParts(ms, timeZone)
  return Date.UTC(seen.year, seen.month - 1, seen.day, seen.hour, seen.minute, seen.second)
}

/**
 * Epoch ms for a wall-clock time in `timeZone` (DST-safe, including skipped-midnight
 * spring-forward transitions such as America/Santiago 2026-09-06). Out-of-range days roll over.
 */
export function zonedWallToMs({ year, month, day, hour = 0, minute = 0 }, timeZone) {
  const target = Date.UTC(year, month - 1, day, hour, minute)
  let ms = target
  let matched = null
  for (let i = 0; i < 3; i++) {
    const seen = seenWallMs(ms, timeZone)
    if (seen === target) {
      matched = ms
      break
    }
    ms += target - seen
  }
  if (matched !== null) {
    let best = matched
    // Ambiguous fall-back wall time: return the earliest matching instant.
    for (const shift of [3_600_000, 1_800_000, 7_200_000]) {
      const earlier = best - shift
      if (seenWallMs(earlier, timeZone) === target) {
        best = earlier
        break
      }
    }
    return best
  }

  // Non-existent wall time inside a spring-forward DST gap (e.g. skipped midnight):
  // find the exact first valid instant at or after `target`.
  let lo = ms
  let hi = ms
  const stepMs = 3_600_000
  for (let i = 0; i < 6 && seenWallMs(lo, timeZone) >= target; i++) lo -= stepMs
  for (let i = 0; i < 6 && seenWallMs(hi, timeZone) < target; i++) hi += stepMs
  if (seenWallMs(lo, timeZone) < target && seenWallMs(hi, timeZone) >= target) {
    let loSec = Math.floor(lo / 1_000)
    let hiSec = Math.ceil(hi / 1_000)
    while (loSec + 1 < hiSec) {
      const midSec = Math.floor((loSec + hiSec) / 2)
      if (seenWallMs(midSec * 1_000, timeZone) >= target) hiSec = midSec
      else loSec = midSec
    }
    return hiSec * 1_000
  }
  return ms
}

/** Local midnight `dayOffset` days from the day containing `ms`. */
export function zonedDayStartMs(ms, timeZone, dayOffset = 0) {
  const p = zonedParts(ms, timeZone)
  return zonedWallToMs({ year: p.year, month: p.month, day: p.day + dayOffset }, timeZone)
}
