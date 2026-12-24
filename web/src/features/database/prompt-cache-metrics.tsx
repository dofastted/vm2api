import { useState } from 'react'
import type { RequestLogStats, StatsBucket } from '@/types/panel-overview'
import { RefreshCw, Table2 } from 'lucide-react'
import {
  CartesianGrid,
  Line,
  LineChart,
  ResponsiveContainer,
  Tooltip,
  XAxis,
  YAxis,
} from 'recharts'
import { fmtNum } from '@/lib/format'
import { useIsMobile } from '@/hooks/use-mobile'
import { Button } from '@/components/ui/button'
import { Skeleton } from '@/components/ui/skeleton'
import { EmptyState } from '@/components/empty-state'
import { errorMessage } from '@/components/query-gate'
import { PanelCard, StatCell } from '@/features/overview/panel-card'
import { formatMetricPercent, promptCacheRate } from './metrics'

export type PromptCacheWindow = '1h' | '6h' | '24h'

type PromptPoint = {
  key: string
  label: string
  cacheRate: number | null
  cacheRatePct: number | null
  input: number
  read: number
  creation: number
}

const WINDOW_HOURS: Record<PromptCacheWindow, number> = {
  '1h': 1,
  '6h': 6,
  '24h': 24,
}

function promptPoints(
  buckets: StatsBucket[],
  window: PromptCacheWindow
): PromptPoint[] {
  const map = new Map(buckets.map((bucket) => [bucket.bucket, bucket]))
  const base = Math.floor(Date.now() / 3_600_000) * 3_600_000
  const points: PromptPoint[] = []
  for (let index = WINDOW_HOURS[window]; index >= 0; index -= 1) {
    const date = new Date(base - index * 3_600_000)
    const key = `${date.toISOString().slice(0, 13)}:00`
    const bucket = map.get(key)
    const input = Number(bucket?.input_tokens || 0)
    const read = Number(bucket?.cache_read_tokens || 0)
    const creation = Number(bucket?.cache_creation_tokens || 0)
    const cacheRate = promptCacheRate({ input, read, creation })
    points.push({
      key,
      label: `${String(date.getHours()).padStart(2, '0')}:00`,
      cacheRate,
      cacheRatePct: cacheRate == null ? null : cacheRate * 100,
      input,
      read,
      creation,
    })
  }
  return points
}

function PromptTip({
  active,
  payload,
}: {
  active?: boolean
  payload?: { payload: PromptPoint }[]
}) {
  const point = active ? payload?.[0]?.payload : undefined
  if (!point) return null
  return (
    <div className='rounded-lg border bg-popover px-3 py-2 text-xs text-popover-foreground shadow-md'>
      <div className='font-medium'>{point.label}</div>
      <dl className='mt-1.5 space-y-0.5 tabular-nums'>
        <div className='flex justify-between gap-4'>
          <dt className='text-muted-foreground'>命中率</dt>
          <dd>{formatMetricPercent(point.cacheRate)}</dd>
        </div>
        <div className='flex justify-between gap-4'>
          <dt className='text-muted-foreground'>读取 / 写入</dt>
          <dd>
            {fmtNum(point.read)} / {fmtNum(point.creation)}
          </dd>
        </div>
        <div className='flex justify-between gap-4'>
          <dt className='text-muted-foreground'>输入</dt>
          <dd>{fmtNum(point.input)}</dd>
        </div>
      </dl>
    </div>
  )
}

export function PromptCacheMetricsPanel({
  stats,
  loading,
  error,
  retrying,
  onRetry,
  window,
  onWindowChange,
}: {
  stats?: RequestLogStats
  loading: boolean
  error: unknown
  retrying?: boolean
  onRetry?: () => void
  window: PromptCacheWindow
  onWindowChange: (window: PromptCacheWindow) => void
}) {
  const isMobile = useIsMobile()
  const [showTable, setShowTable] = useState(false)
  const input = Number(stats?.window?.input_tokens || 0)
  const read = Number(stats?.window?.cache_read_tokens || 0)
  const creation = Number(stats?.window?.cache_creation_tokens || 0)
  const rate = promptCacheRate({ input, read, creation })
  const points = promptPoints(stats?.buckets || [], window)
  const hasRate = points.some((point) => point.cacheRate != null)
  const chartSummary = `${window} 窗口提示词缓存命中率为 ${formatMetricPercent(rate)}，读取 ${fmtNum(read)}，写入 ${fmtNum(creation)}，输入 ${fmtNum(input)}。`

  return (
    <PanelCard
      title='提示词缓存'
      meta='request_logs · 按小时'
      action={
        <div className='flex flex-wrap items-center gap-2'>
          {hasRate ? (
            <Button
              type='button'
              size='sm'
              variant={showTable ? 'secondary' : 'outline'}
              aria-expanded={showTable}
              onClick={() => setShowTable((prev) => !prev)}
              className='h-7 px-2.5 text-xs'
            >
              <Table2 aria-hidden='true' className='size-3.5' />
              {showTable ? '收起明细表' : '数据明细表'}
            </Button>
          ) : null}
          <div
            role='group'
            className='flex items-center gap-1'
            aria-label='提示词缓存统计窗口'
          >
            {(['1h', '6h', '24h'] as const).map((item) => (
              <Button
                key={item}
                type='button'
                size='sm'
                variant={window === item ? 'secondary' : 'ghost'}
                aria-pressed={window === item}
                onClick={() => onWindowChange(item)}
                className='h-7 min-w-10 px-2 text-xs'
              >
                {item}
              </Button>
            ))}
          </div>
        </div>
      }
    >
      {loading ? (
        <div
          className='space-y-4 p-4'
          role='status'
          aria-label='正在加载提示词缓存指标'
        >
          <div className='grid grid-cols-2 gap-3 sm:grid-cols-4'>
            {Array.from({ length: 4 }).map((_, index) => (
              <Skeleton key={index} className='h-16' />
            ))}
          </div>
          <Skeleton className='h-56' />
        </div>
      ) : error ? (
        <div
          role='alert'
          className='flex flex-col items-center gap-3 px-4 py-8 text-center text-sm text-destructive'
        >
          <p>提示词缓存统计加载失败：{errorMessage(error)}</p>
          {onRetry ? (
            <Button
              type='button'
              variant='outline'
              size='sm'
              loading={retrying}
              onClick={onRetry}
            >
              <RefreshCw className='size-3.5' aria-hidden='true' />
              重试加载
            </Button>
          ) : null}
        </div>
      ) : (
        <>
          <div className='grid grid-cols-2 gap-px bg-border/60 sm:grid-cols-4'>
            <StatCell
              label='缓存命中率'
              value={formatMetricPercent(rate)}
              hint='读取 /（输入 + 读取 + 写入）'
            />
            <StatCell
              label='缓存读取'
              value={fmtNum(read)}
              hint='cache read tokens'
            />
            <StatCell
              label='缓存写入'
              value={fmtNum(creation)}
              hint='cache creation tokens'
            />
            <StatCell
              label='提示词总量'
              value={fmtNum(input + read + creation)}
              hint={`${window} 窗口`}
            />
          </div>

          <figure className='min-h-[240px] border-t px-2 pt-4 pb-2'>
            <figcaption className='sr-only'>{chartSummary}</figcaption>
            {hasRate ? (
              <>
                <div aria-hidden='true' inert className='h-[224px] w-full'>
                  <ResponsiveContainer
                    width='100%'
                    height='100%'
                    minHeight={224}
                  >
                    <LineChart
                      accessibilityLayer={false}
                      data={points}
                      margin={{
                        top: 4,
                        right: 12,
                        bottom: 0,
                        left: isMobile ? 0 : -8,
                      }}
                    >
                      <CartesianGrid
                        vertical={false}
                        stroke='var(--border)'
                        strokeOpacity={0.6}
                      />
                      <XAxis
                        dataKey='label'
                        tickLine={false}
                        axisLine={false}
                        interval='preserveStartEnd'
                        minTickGap={24}
                        tick={{
                          fontSize: isMobile ? 12 : 10.5,
                          fill: 'var(--muted-foreground)',
                        }}
                      />
                      <YAxis
                        domain={[0, 100]}
                        tickLine={false}
                        axisLine={false}
                        width={44}
                        tickFormatter={(value: number) => `${value}%`}
                        tick={{
                          fontSize: isMobile ? 12 : 10.5,
                          fill: 'var(--muted-foreground)',
                        }}
                      />
                      <Tooltip
                        content={<PromptTip />}
                        isAnimationActive={false}
                      />
                      <Line
                        type='monotone'
                        dataKey='cacheRatePct'
                        stroke='var(--chart-1)'
                        strokeWidth={2}
                        dot={{
                          r: 2.5,
                          fill: 'var(--chart-1)',
                          strokeWidth: 0,
                        }}
                        activeDot={{ r: 4 }}
                        connectNulls={false}
                        isAnimationActive={false}
                      />
                    </LineChart>
                  </ResponsiveContainer>
                </div>
                {showTable ? (
                  <div
                    tabIndex={0}
                    role='region'
                    aria-label='提示词缓存分小时统计表'
                    className='mt-3 overflow-x-auto border-t pt-2'
                  >
                    <table className='w-full text-left text-xs tabular-nums'>
                      <caption className='sr-only'>
                        {window} 窗口提示词缓存按小时明细
                      </caption>
                      <thead>
                        <tr className='border-b text-muted-foreground'>
                          <th scope='col' className='px-2 py-1.5 font-medium'>
                            时间
                          </th>
                          <th scope='col' className='px-2 py-1.5 font-medium'>
                            命中率
                          </th>
                          <th scope='col' className='px-2 py-1.5 font-medium'>
                            读取
                          </th>
                          <th scope='col' className='px-2 py-1.5 font-medium'>
                            写入
                          </th>
                          <th scope='col' className='px-2 py-1.5 font-medium'>
                            输入
                          </th>
                        </tr>
                      </thead>
                      <tbody>
                        {points.map((point) => (
                          <tr
                            key={point.key}
                            className='border-b last:border-0'
                          >
                            <th scope='row' className='px-2 py-1.5 font-normal'>
                              {point.label}
                            </th>
                            <td className='px-2 py-1.5'>
                              {formatMetricPercent(point.cacheRate)}
                            </td>
                            <td className='px-2 py-1.5'>
                              {fmtNum(point.read)}
                            </td>
                            <td className='px-2 py-1.5'>
                              {fmtNum(point.creation)}
                            </td>
                            <td className='px-2 py-1.5'>
                              {fmtNum(point.input)}
                            </td>
                          </tr>
                        ))}
                      </tbody>
                    </table>
                  </div>
                ) : null}
              </>
            ) : (
              <div className='grid min-h-[224px] place-items-center'>
                <EmptyState reason='所选窗口没有可计算的提示词 token；产生请求后会显示缓存趋势。' />
              </div>
            )}
          </figure>
        </>
      )}
    </PanelCard>
  )
}
