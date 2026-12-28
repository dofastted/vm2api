import { useState } from 'react'
import { useQuery } from '@tanstack/react-query'
import type { StatsRange } from '@/types/panel-statistics'
import type { UsageLogsOverview } from '@/types/panel-usage-logs'
import {
  formatCurrency,
  formatDuration,
  formatTokenAmount,
} from '@/lib/usage-format'
import { cn } from '@/lib/utils'
import { Skeleton } from '@/components/ui/skeleton'
import { BentoCard } from './bento'
import { statisticsQueryOptions, usageOverviewQueryOptions } from './queries'
import {
  COARSE_TAP,
  cacheHitClass,
  detailSinceNote,
  formatTtft,
} from './stats-format'

type HistoryRange = Exclude<StatsRange, 'today'>

const HISTORY_RANGES: { id: HistoryRange; label: string }[] = [
  { id: '7days', label: '近 7 天（含今天）' },
  { id: '30days', label: '近 30 天（含今天）' },
  { id: 'thisMonth', label: '本月' },
]

type UsageSnapshot = {
  requests: number
  errors: number
  actualCost: number
  tokens: number
  inputTokens: number
  outputTokens: number
  cacheCreationTokens: number
  cacheCreation5mTokens: number
  cacheCreation1hTokens: number
  cacheReadTokens: number
  cacheHitRate: number
  avgDurationMs: number | null
  avgTtftMs: number | null
}

function parameterRows(get: (key: keyof UsageSnapshot) => number | null) {
  const num = (k: keyof UsageSnapshot) => get(k) ?? 0
  const hit = num('cacheHitRate') * 100
  return [
    ['请求', num('requests').toLocaleString()],
    ['失败', num('errors').toLocaleString()],
    ['实扣', formatCurrency(num('actualCost'))],
    ['总 Token', formatTokenAmount(num('tokens'))],
    ['输入', formatTokenAmount(num('inputTokens'))],
    ['输出', formatTokenAmount(num('outputTokens'))],
    ['缓存写入', formatTokenAmount(num('cacheCreationTokens'))],
    ['缓存写入 5m', formatTokenAmount(num('cacheCreation5mTokens'))],
    ['缓存写入 1h', formatTokenAmount(num('cacheCreation1hTokens'))],
    ['缓存读取', formatTokenAmount(num('cacheReadTokens'))],
    ['缓存命中率', `${hit.toFixed(1)}%`, cacheHitClass(hit)],
    ['平均响应', formatDuration(get('avgDurationMs'))],
    ['平均 TTFT', formatTtft(get('avgTtftMs'))],
  ] as const
}

function ParameterGrid({ rows }: { rows: ReturnType<typeof parameterRows> }) {
  return (
    <dl className='grid grid-cols-2 gap-x-4 gap-y-3 sm:grid-cols-3'>
      {rows.map(([label, value, className]) => (
        <div key={label} className='min-w-0'>
          <dt className='text-xs text-muted-foreground'>{label}</dt>
          <dd
            className={cn(
              'truncate font-mono text-sm font-medium tabular-nums',
              className
            )}
          >
            {value}
          </dd>
        </div>
      ))}
    </dl>
  )
}

function LoadingGrid() {
  return (
    <div role='status' aria-busy='true' aria-label='加载用量'>
      <Skeleton aria-hidden='true' className='h-28 w-full' />
    </div>
  )
}

/** 租户统计：今日明细，以及 7 天 / 30 天 / 本月的同一组参数。 */
export function TenantUsage({ tz }: { tz: string }) {
  const [history, setHistory] = useState<HistoryRange>('7days')
  const overview = useQuery(usageOverviewQueryOptions(tz))
  const past = useQuery(statisticsQueryOptions(history, 'model', tz))
  const today = overview.data
    ? parameterRows(
        (k) =>
          overview.data[
            `today${k[0].toUpperCase()}${k.slice(1)}` as keyof UsageLogsOverview
          ] as number | null
      )
    : null
  const historySnapshot =
    past.data && !past.isPlaceholderData
      ? parameterRows((k) => past.data.totals[k])
      : null
  const partialNote = historySnapshot
    ? detailSinceNote(past.data?.detailSince, tz)
    : null

  return (
    <div className='grid gap-6 lg:grid-cols-2'>
      <BentoCard>
        <div className='mb-3'>
          <h2 className='text-sm font-semibold'>今日用量</h2>
          <p className='text-xs text-muted-foreground'>按北京时间的自然日</p>
        </div>
        {today ? (
          <ParameterGrid rows={today} />
        ) : overview.isError ? (
          <p className='text-sm text-muted-foreground'>今日用量加载失败</p>
        ) : (
          <LoadingGrid />
        )}
      </BentoCard>
      <BentoCard>
        <div className='mb-3 flex flex-wrap items-start justify-between gap-2'>
          <div>
            <h2 className='text-sm font-semibold'>区间用量</h2>
            <p className='text-xs text-muted-foreground'>
              同一组参数，按所选窗口合计
            </p>
          </div>
          <div
            role='group'
            aria-label='时间范围'
            className='inline-flex rounded-md border bg-muted/30 p-0.5'
          >
            {HISTORY_RANGES.map((item) => (
              <button
                key={item.id}
                type='button'
                aria-pressed={history === item.id}
                onClick={() => setHistory(item.id)}
                className={cn(
                  COARSE_TAP,
                  'min-h-6 cursor-pointer rounded px-2 py-1 text-xs font-medium',
                  history === item.id
                    ? 'bg-primary/10 text-primary max-md:text-foreground'
                    : 'text-muted-foreground hover:text-foreground'
                )}
              >
                {item.label}
              </button>
            ))}
          </div>
        </div>
        {partialNote ? (
          <p className='mb-3 text-xs text-muted-foreground'>{partialNote}</p>
        ) : null}
        {historySnapshot ? (
          <ParameterGrid rows={historySnapshot} />
        ) : past.isError ? (
          <p className='text-sm text-muted-foreground'>区间用量加载失败</p>
        ) : (
          <LoadingGrid />
        )}
      </BentoCard>
    </div>
  )
}
