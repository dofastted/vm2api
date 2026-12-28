import type { RefObject } from 'react'
import type {
  StatsDimension,
  StatsMetric,
  StatsSeries,
} from '@/types/panel-statistics'
import {
  Area,
  AreaChart,
  CartesianGrid,
  ResponsiveContainer,
  Tooltip,
  XAxis,
  YAxis,
} from 'recharts'
import { useIsMobile } from '@/hooks/use-mobile'
import { ModelVendorIcon } from '@/components/model-vendor-icon'
import {
  formatBucketTick,
  formatBucketTitle,
  seriesColor,
} from './stats-format'

export type StatisticsAreaChartProps = {
  ariaLabel: string
  chartHeight: number
  rows: Record<string, string | number>[]
  series: StatsSeries[]
  drawOrder: StatsSeries[]
  byDataKey: Map<string, { s: StatsSeries; index: number }>
  metric: StatsMetric
  chartMode: 'overlay' | 'stacked'
  resolution: 'hour' | 'day'
  tz: string
  activeDimension: StatsDimension
  tooltipScrollRef: RefObject<HTMLDivElement | null>
  seriesLabel: (series: StatsSeries) => string
  formatMetric: (metric: StatsMetric, value: number) => string
}

function TooltipSeriesName({
  series,
  dimension,
  label,
}: {
  series: StatsSeries
  dimension: StatsDimension
  label: string
}) {
  const showIcon = dimension === 'model' && !series.id.startsWith('__')
  return (
    <>
      {showIcon ? <ModelVendorIcon modelId={series.name} /> : null}
      <span className='truncate' title={label}>
        {label}
      </span>
    </>
  )
}

export default function StatisticsAreaChart({
  ariaLabel,
  chartHeight,
  rows,
  series,
  drawOrder,
  byDataKey,
  metric,
  chartMode,
  resolution,
  tz,
  activeDimension,
  tooltipScrollRef,
  seriesLabel,
  formatMetric,
}: StatisticsAreaChartProps) {
  const isMobile = useIsMobile()
  const tick = {
    fontSize: isMobile ? 12 : 10,
    fill: 'var(--muted-foreground)',
  }
  return (
    <div role='img' aria-label={ariaLabel}>
      <ResponsiveContainer width='100%' height={chartHeight}>
        <AreaChart
          data={rows}
          margin={{ left: isMobile ? 0 : 8, right: 8, top: 8, bottom: 0 }}
        >
          <defs>
            {series.map((s, index) => (
              <linearGradient
                key={s.dataKey}
                id={`fill-stats-${s.dataKey}`}
                x1='0'
                y1='0'
                x2='0'
                y2='1'
              >
                <stop
                  offset='5%'
                  stopColor={seriesColor(index)}
                  stopOpacity={0.8}
                />
                <stop
                  offset='95%'
                  stopColor={seriesColor(index)}
                  stopOpacity={0.1}
                />
              </linearGradient>
            ))}
          </defs>
          <CartesianGrid
            vertical={false}
            strokeDasharray='3 3'
            className='stroke-border/30 dark:stroke-white/[0.06]'
          />
          <XAxis
            dataKey='date'
            tickLine={false}
            axisLine={false}
            tickMargin={8}
            minTickGap={24}
            tickFormatter={(value: string) =>
              formatBucketTick(value, resolution, tz)
            }
            tick={tick}
          />
          <YAxis
            tickLine={false}
            axisLine={false}
            tickMargin={8}
            width={metric === 'actualCost' ? 'auto' : 56}
            domain={[0, 'dataMax']}
            tickFormatter={(value: number) => formatMetric(metric, value)}
            tick={tick}
          />
          <Tooltip
            cursor={{
              stroke: 'var(--primary)',
              strokeWidth: 1,
              strokeDasharray: '4 4',
            }}
            reverseDirection={{ x: false, y: true }}
            wrapperStyle={{ zIndex: 1000 }}
            content={({ active, payload, label }) => {
              if (!active || !payload?.length) return null
              const tooltipRows = payload
                .map((entry) => ({
                  entry,
                  value: Number(entry.value ?? 0),
                  meta: byDataKey.get(String(entry.dataKey ?? '')),
                }))
                .filter((row) => !Number.isNaN(row.value) && row.value !== 0)
                .sort((a, b) => b.value - a.value)
              if (!tooltipRows.length) return null
              return (
                <div
                  ref={tooltipScrollRef}
                  className='min-w-[180px] overflow-y-auto rounded-lg border bg-background shadow-sm'
                  style={{ maxHeight: 'min(80vh, 720px)' }}
                >
                  <div className='sticky top-0 z-10 border-b border-border/50 bg-background px-3 py-2 text-center text-xs font-medium'>
                    {formatBucketTitle(String(label ?? ''), resolution, tz)}
                  </div>
                  <div className='space-y-1.5 p-3'>
                    {tooltipRows.map(({ entry, value, meta }) => (
                      <div
                        key={String(entry.dataKey)}
                        className='flex items-center justify-between gap-3 text-xs'
                      >
                        <div className='flex min-w-0 items-center gap-2'>
                          <div
                            className='h-2 w-2 flex-shrink-0 rounded-full'
                            style={{ backgroundColor: entry.color }}
                          />
                          {meta ? (
                            <TooltipSeriesName
                              series={meta.s}
                              dimension={activeDimension}
                              label={seriesLabel(meta.s)}
                            />
                          ) : (
                            <span className='truncate'>
                              {String(entry.dataKey)}
                            </span>
                          )}
                        </div>
                        <span className='font-mono font-medium'>
                          {formatMetric(metric, value)}
                        </span>
                      </div>
                    ))}
                  </div>
                </div>
              )
            }}
          />
          {drawOrder.map((s) => {
            const index = byDataKey.get(s.dataKey)?.index ?? 0
            return (
              <Area
                key={s.dataKey}
                dataKey={s.dataKey}
                name={seriesLabel(s)}
                type='monotone'
                fill={`url(#fill-stats-${s.dataKey})`}
                stroke={seriesColor(index)}
                strokeWidth={2}
                stackId={chartMode === 'stacked' ? 'a' : undefined}
                isAnimationActive={false}
              />
            )
          })}
        </AreaChart>
      </ResponsiveContainer>
    </div>
  )
}
