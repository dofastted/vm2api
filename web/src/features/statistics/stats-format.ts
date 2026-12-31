import type { StatsRange, StatsResolution } from '@/types/panel-statistics'

const SERIES_PALETTE = [
  'var(--chart-1)',
  'var(--chart-2)',
  'var(--chart-3)',
  'var(--chart-4)',
  'var(--chart-5)',
  'hsl(15, 85%, 60%)',
  'hsl(195, 85%, 60%)',
  'hsl(285, 85%, 60%)',
  'hsl(135, 85%, 50%)',
  'hsl(45, 85%, 55%)',
] as const

export function seriesColor(index: number): string {
  const size = SERIES_PALETTE.length
  return SERIES_PALETTE[((index % size) + size) % size]
}

export const STATS_RANGES: { id: StatsRange; label: string }[] = [
  { id: 'today', label: '今天' },
  { id: '7days', label: '近 7 天（含今天）' },
  { id: '30days', label: '近 30 天（含今天）' },
  { id: 'thisMonth', label: '本月' },
]

const formatters = new Map<string, Intl.DateTimeFormat>()

function zonedParts(iso: string, timeZone: string) {
  let fmt = formatters.get(timeZone)
  if (!fmt) {
    fmt = new Intl.DateTimeFormat('en-US', {
      timeZone,
      year: 'numeric',
      month: 'numeric',
      day: 'numeric',
      hour: '2-digit',
      minute: '2-digit',
      hourCycle: 'h23',
    })
    formatters.set(timeZone, fmt)
  }
  const parts: Record<string, string> = {}
  for (const part of fmt.formatToParts(new Date(iso))) {
    parts[part.type] = part.value
  }
  return {
    year: parts.year,
    month: Number(parts.month),
    day: Number(parts.day),
    time: `${parts.hour}:${parts.minute}`,
  }
}

const ZH_MONTHS = [
  '一月',
  '二月',
  '三月',
  '四月',
  '五月',
  '六月',
  '七月',
  '八月',
  '九月',
  '十月',
  '十一月',
  '十二月',
]

export function formatBucketTick(
  iso: string,
  resolution: StatsResolution,
  timeZone: string
): string {
  if (!iso || Number.isNaN(Date.parse(iso))) return ''
  const p = zonedParts(iso, timeZone)
  return resolution === 'hour' ? p.time : `${p.month}/${p.day}`
}

export function formatBucketTitle(
  iso: string,
  resolution: StatsResolution,
  timeZone: string
): string {
  if (!iso || Number.isNaN(Date.parse(iso))) return ''
  const p = zonedParts(iso, timeZone)
  const month = ZH_MONTHS[p.month - 1]
  return resolution === 'hour'
    ? `${month} ${p.day} ${p.time}`
    : `${p.year} ${month} ${p.day}`
}

export function percentChange(
  current: number | null | undefined,
  previous: number | null | undefined
): number | null {
  if (current == null || previous == null) return null
  if (!Number.isFinite(current) || !Number.isFinite(previous)) return null
  if (previous === 0) return current > 0 ? 100 : 0
  return Math.round(((current - previous) / previous) * 100)
}

type SessionDisplay = {
  label: 'FAIL' | 'LIVE' | 'IDLE'
  tooltip: string
  color: string
  pulse: boolean
}

const LIVE_WINDOW_MS = 60_000

export function sessionDisplay(
  session: {
    lastStatus: number | null
    lastAt: string
    in_progress?: boolean
    inProgress?: boolean
    inflight_count?: number
    inflightCount?: number
  },
  now: number = Date.now()
): SessionDisplay {
  const rawCount = session.inflight_count ?? session.inflightCount
  const inflightCount =
    typeof rawCount === 'number' && Number.isFinite(rawCount) && rawCount > 0
      ? Math.trunc(rawCount)
      : 0
  const flag = session.in_progress ?? session.inProgress
  if (flag === true || (flag !== false && inflightCount > 0)) {
    return {
      label: 'LIVE',
      tooltip:
        inflightCount > 1 ? `有请求进行中 ×${inflightCount}` : '有请求进行中',
      color: 'text-emerald-500 dark:text-emerald-400',
      pulse: true,
    }
  }
  if (session.lastStatus != null && session.lastStatus >= 400) {
    return {
      label: 'FAIL',
      tooltip: `最近一次请求失败（HTTP ${session.lastStatus}）`,
      color: 'text-rose-500 dark:text-rose-400',
      pulse: true,
    }
  }
  const last = Date.parse(session.lastAt)
  if (Number.isFinite(last) && now - last <= LIVE_WINDOW_MS) {
    return {
      label: 'LIVE',
      tooltip: '最近 1 分钟内有请求完成',
      color: 'text-emerald-500 dark:text-emerald-400',
      pulse: true,
    }
  }
  return {
    label: 'IDLE',
    tooltip: '会话空闲，无活跃请求',
    color: 'text-muted-foreground/50',
    pulse: false,
  }
}

export const COARSE_TAP =
  'relative pointer-coarse:after:absolute pointer-coarse:after:top-1/2 pointer-coarse:after:left-1/2 pointer-coarse:after:size-full pointer-coarse:after:min-h-11 pointer-coarse:after:min-w-11 pointer-coarse:after:-translate-x-1/2 pointer-coarse:after:-translate-y-1/2'

export function cacheHitClass(pct: number) {
  if (pct >= 85) return 'text-green-600 dark:text-green-400'
  if (pct >= 60) return 'text-yellow-600 dark:text-yellow-400'
  return 'text-orange-600 dark:text-orange-400'
}

export function detailSinceNote(
  detailSince: string | null | undefined,
  timeZone: string
): string | null {
  if (!detailSince || Number.isNaN(Date.parse(detailSince))) return null
  const p = zonedParts(detailSince, timeZone)
  return `逐条日志已清理到 ${p.month}/${p.day} ${p.time}，此前的请求未计入`
}

export function formatTtft(ms: number | null) {
  return ms && ms > 0 ? `${Math.round(ms).toLocaleString()} ms` : '-'
}
