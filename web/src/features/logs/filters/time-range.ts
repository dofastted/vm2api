import {
  addDays,
  differenceInCalendarDays,
  endOfWeek,
  format,
  isValid,
  parse,
  startOfWeek,
} from 'date-fns'

export type QuickPeriod = 'today' | 'yesterday' | 'last7days' | 'last30days'
export type QuickTimePreset = 'today' | 'this-week'
export type DateRangeStrings = { startDate?: string; endDate?: string }

export const QUICK_PERIODS: QuickPeriod[] = [
  'today',
  'yesterday',
  'last7days',
  'last30days',
]

const DATE_FMT = 'yyyy-MM-dd'

export function formatDate(date: Date): string {
  return format(date, DATE_FMT)
}

export function parseDate(value: string): Date {
  return parse(value, DATE_FMT, new Date())
}

export function inclusiveEndFromExclusive(endTime: number): number {
  return Math.max(0, endTime - 1000)
}

export function formatClock(timestamp: number): string {
  return format(new Date(timestamp), 'HH:mm:ss')
}

export function dateWithClockToTimestamp(
  date: string,
  clock: string
): number | undefined {
  const [h = 0, m = 0, s = 0] = clock.split(':').map((part) => Number(part))
  const day = parseDate(date)
  if (!isValid(day) || formatDate(day) !== date) return undefined
  if (![h, m, s].every(Number.isFinite)) return undefined
  day.setHours(h, m, s, 0)
  return day.getTime()
}

export function getDateRangeForPeriod(
  period: QuickPeriod,
  now = new Date()
): Required<DateRangeStrings> {
  const today = formatDate(now)
  switch (period) {
    case 'yesterday': {
      const y = formatDate(addDays(now, -1))
      return { startDate: y, endDate: y }
    }
    case 'last7days':
      return { startDate: formatDate(addDays(now, -6)), endDate: today }
    case 'last30days':
      return { startDate: formatDate(addDays(now, -29)), endDate: today }
    default:
      return { startDate: today, endDate: today }
  }
}

export function detectQuickPeriod(
  startDate: string | undefined,
  endDate: string | undefined,
  now = new Date()
): QuickPeriod | null {
  if (!startDate || !endDate) return null
  for (const period of QUICK_PERIODS) {
    const range = getDateRangeForPeriod(period, now)
    if (range.startDate === startDate && range.endDate === endDate)
      return period
  }
  return null
}

export function shiftDateRange(
  range: Required<DateRangeStrings>,
  direction: 'prev' | 'next'
): Required<DateRangeStrings> {
  const start = parseDate(range.startDate)
  const end = parseDate(range.endDate)
  const span = differenceInCalendarDays(end, start) + 1
  const delta = direction === 'prev' ? -span : span
  return {
    startDate: formatDate(addDays(start, delta)),
    endDate: formatDate(addDays(end, delta)),
  }
}

export function getQuickTimeRange(
  preset: QuickTimePreset,
  now = new Date()
): { startTime: number; endTime: number } {
  const startDay =
    preset === 'this-week' ? startOfWeek(now, { weekStartsOn: 1 }) : now
  const endDay =
    preset === 'this-week' ? endOfWeek(now, { weekStartsOn: 1 }) : now
  const startTime = dateWithClockToTimestamp(formatDate(startDay), '00:00:00')
  const endInclusive = dateWithClockToTimestamp(formatDate(endDay), '23:59:59')
  return { startTime: startTime ?? 0, endTime: (endInclusive ?? 0) + 1000 }
}

export function detectQuickTimePreset(
  startTime: number | undefined,
  endTime: number | undefined,
  now = new Date()
): QuickTimePreset | null {
  if (startTime == null || endTime == null) return null
  for (const preset of ['today', 'this-week'] as const) {
    const range = getQuickTimeRange(preset, now)
    if (range.startTime === startTime && range.endTime === endTime)
      return preset
  }
  return null
}
