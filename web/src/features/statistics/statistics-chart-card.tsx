import {
  Component,
  type ComponentType,
  createElement,
  type ReactNode,
  Suspense,
  lazy,
  useContext,
  useEffect,
  useMemo,
  useRef,
  useState,
} from 'react'
import { QueryClientContext, useQuery } from '@tanstack/react-query'
import type {
  StatsDimension,
  StatsMetric,
  StatsRange,
  StatsSeries,
} from '@/types/panel-statistics'
import { formatCurrency, formatTokenAmount } from '@/lib/usage-format'
import { cn } from '@/lib/utils'
import { Button } from '@/components/ui/button'
import { ModelVendorIcon } from '@/components/model-vendor-icon'
import { ChartSkeleton } from '@/components/page-skeletons'
import { BentoCard } from './bento'
import { statisticsQueryOptions } from './queries'
import type { StatisticsAreaChartProps } from './statistics-area-chart'
import {
  getResolvedStatisticsAreaChart,
  preloadStatisticsAreaChart,
  warmStatisticsAreaChart,
} from './statistics-area-chart-loader'
import {
  COARSE_TAP,
  STATS_RANGES,
  detailSinceNote,
  formatBucketTitle,
  seriesColor,
} from './stats-format'

const LazyChartTable = lazy(() => import('./statistics-chart-table'))

// 模块加载时静默预热 recharts 分包，既避免阻塞 /statistics 首屏渲染，也不产生未捕获拒绝。
void warmStatisticsAreaChart()

function ChartChunkFallback({
  height,
  onRetry,
}: {
  height: number
  onRetry: () => void
}) {
  return (
    <div
      role='alert'
      className='flex flex-col items-center justify-center gap-2 text-sm text-destructive'
      style={{ height }}
    >
      <span>图表组件加载失败</span>
      <Button type='button' size='sm' variant='outline' onClick={onRetry}>
        重试
      </Button>
    </div>
  )
}

function AsyncStatisticsAreaChart(props: StatisticsAreaChartProps) {
  const [attempt, setAttempt] = useState(0)
  const [loaded, setLoaded] =
    useState<ComponentType<StatisticsAreaChartProps> | null>(() =>
      getResolvedStatisticsAreaChart()
    )
  const [failed, setFailed] = useState(false)
  const Resolved = loaded ?? getResolvedStatisticsAreaChart()

  useEffect(() => {
    if (Resolved) return
    let cancelled = false
    preloadStatisticsAreaChart()
      .then((mod) => {
        if (!cancelled) {
          setLoaded(() => mod.default)
          setFailed(false)
        }
      })
      .catch(() => {
        if (!cancelled) setFailed(true)
      })
    return () => {
      cancelled = true
    }
  }, [Resolved, attempt])

  if (Resolved) {
    return (
      <ChartChunkErrorBoundary
        height={props.chartHeight}
        onRetry={() => {
          setFailed(false)
          setAttempt((n) => n + 1)
        }}
      >
        {createElement(Resolved, props)}
      </ChartChunkErrorBoundary>
    )
  }

  if (failed) {
    return (
      <ChartChunkFallback
        height={props.chartHeight}
        onRetry={() => {
          setFailed(false)
          setAttempt((n) => n + 1)
        }}
      />
    )
  }

  return (
    <div role='status' aria-busy='true' aria-label='加载图表'>
      <ChartSkeleton height={props.chartHeight} showTabs={false} />
    </div>
  )
}

class ChartChunkErrorBoundary extends Component<
  {
    height: number
    onRetry: () => void
    children: ReactNode
  },
  { hasError: boolean }
> {
  state = { hasError: false }

  static getDerivedStateFromError() {
    return { hasError: true }
  }

  private handleRetry = () => {
    this.setState({ hasError: false })
    this.props.onRetry()
  }

  render() {
    if (this.state.hasError) {
      return (
        <ChartChunkFallback
          height={this.props.height}
          onRetry={this.handleRetry}
        />
      )
    }
    return this.props.children
  }
}

const METRIC_TABS: { id: StatsMetric; label: string }[] = [
  { id: 'actualCost', label: '实扣金额' },
  { id: 'requests', label: '总API调用次数' },
  { id: 'tokens', label: '总 Token 数' },
]

const DIMENSION_LABELS: Record<StatsDimension, string> = {
  user: '用户',
  key: '密钥',
  model: '模型',
  vm: '槽位',
}

function seriesLabel(series: StatsSeries): string {
  return series.id === '__others__' ? '其他' : series.name || series.id
}

function formatMetric(metric: StatsMetric, value: number): string {
  if (metric === 'actualCost') return formatCurrency(value)
  if (metric === 'tokens') return formatTokenAmount(value)
  return value.toLocaleString()
}

function SeriesName({
  series,
  dimension,
  className,
}: {
  series: StatsSeries
  dimension: StatsDimension
  className?: string
}) {
  const label = seriesLabel(series)
  const showIcon = dimension === 'model' && !series.id.startsWith('__')
  return (
    <>
      {showIcon ? <ModelVendorIcon modelId={series.name} /> : null}
      <span className={className} title={label}>
        {label}
      </span>
    </>
  )
}

export function StatisticsChartCard({
  dimensions,
  tz,
  className,
  dimensionLabels,
}: {
  /** 当前角色可用的维度，第一个为默认值。 */
  dimensions: StatsDimension[]
  tz: string
  className?: string
  dimensionLabels?: Partial<Record<StatsDimension, string>>
}) {
  const queryClient = useContext(QueryClientContext)
  const [range, setRange] = useState<StatsRange>('today')
  const [dimension, setDimension] = useState<StatsDimension>(dimensions[0])
  const [metric, setMetric] = useState<StatsMetric>('actualCost')
  const [chartMode, setChartMode] = useState<'overlay' | 'stacked'>('overlay')
  const [viewMode, setViewMode] = useState<'chart' | 'table'>('chart')
  // 记被隐藏的序列 id（而非已选）：5s 轮询带来的新序列默认可见，且 id 跨刷新稳定。
  const [hidden, setHidden] = useState<Set<string>>(() => new Set())
  const activeDimension = dimensions.includes(dimension)
    ? dimension
    : dimensions[0]

  const stats = useQuery(statisticsQueryOptions(range, activeDimension, tz))
  const prefetchStats = (
    nextRange: StatsRange,
    nextDimension: StatsDimension
  ) => {
    if (
      !queryClient ||
      (nextRange === range && nextDimension === activeDimension)
    )
      return
    void queryClient.prefetchQuery(
      statisticsQueryOptions(nextRange, nextDimension, tz)
    )
  }
  const data = stats.isPlaceholderData ? undefined : stats.data
  const awaitingSelection = stats.isPlaceholderData || stats.isLoading
  const series = useMemo(() => data?.series ?? [], [data])
  const totalsOf = (s: StatsSeries) => data?.seriesTotals[s.dataKey]
  const hasUsage = (s: StatsSeries) => {
    const totals = totalsOf(s)
    return Boolean(
      totals &&
      (totals.actualCost > 0 || totals.requests > 0 || totals.tokens > 0)
    )
  }

  const enableFilter = series.length > 1
  const visible = enableFilter
    ? series.filter((s) => !hidden.has(s.id))
    : series
  const visibleTotal = (data?.metrics[metric] ?? []).reduce(
    (sum, row) =>
      sum + visible.reduce((acc, s) => acc + (Number(row[s.dataKey]) || 0), 0),
    0
  )
  // overlay 时把总量大的画在最底层，避免小序列被盖住。
  const drawOrder =
    chartMode === 'overlay'
      ? [...visible].sort(
          (a, b) => (totalsOf(b)?.[metric] ?? 0) - (totalsOf(a)?.[metric] ?? 0)
        )
      : visible
  const byDataKey = new Map(series.map((s, index) => [s.dataKey, { s, index }]))

  const changeRange = (next: StatsRange) => {
    setRange(next)
    setHidden(new Set())
  }
  const changeDimension = (next: StatsDimension) => {
    setDimension(next)
    setHidden(new Set())
  }
  const toggleSeries = (id: string) => {
    setHidden((prev) => {
      const next = new Set(prev)
      if (next.has(id)) {
        next.delete(id)
        return next
      }
      // 至少保留一条可见；hidden 可能残留已不在当前序列里的 id，按当前序列计数。
      if (series.filter((s) => !next.has(s.id)).length > 1) next.add(id)
      return next
    })
  }
  const keepFirstWithUsage = () => {
    const keep = (series.find(hasUsage) ?? series[0])?.id
    if (keep == null) return
    setHidden(new Set(series.filter((s) => s.id !== keep).map((s) => s.id)))
  }

  const chartWrapperRef = useRef<HTMLDivElement>(null)
  const tooltipScrollRef = useRef<HTMLDivElement>(null)
  // 序列多时 tooltip 会出现滚动条；鼠标停在图上时把滚轮转交给 tooltip。
  useEffect(() => {
    const wrapper = chartWrapperRef.current
    if (!wrapper) return
    const onWheel = (event: WheelEvent) => {
      const box = tooltipScrollRef.current
      if (!box) return
      const max = box.scrollHeight - box.clientHeight
      if (max <= 0) return
      const delta =
        event.deltaY *
        (event.deltaMode === 1 ? 16 : event.deltaMode === 2 ? 240 : 1)
      if (!Number.isFinite(delta) || delta === 0) return
      const next = Math.min(max, Math.max(0, box.scrollTop + delta))
      if (next === box.scrollTop) return
      box.scrollTop = next
      event.preventDefault()
    }
    wrapper.addEventListener('wheel', onWheel, { passive: false })
    return () => wrapper.removeEventListener('wheel', onWheel)
  }, [])

  const dimLabel =
    dimensionLabels?.[activeDimension] ?? DIMENSION_LABELS[activeDimension]
  const resolution = data?.resolution ?? 'hour'
  const chartHeight = enableFilter ? 240 : 280
  const failed = Boolean(stats.error) && !stats.isPlaceholderData && !data
  const partialNote = detailSinceNote(data?.detailSince, tz)
  const allVisible = hidden.size === 0
  const oneVisible = visible.length <= 1

  return (
    <BentoCard
      className={cn(
        'min-h-[300px] overflow-visible p-0 hover:z-20 md:p-1',
        className
      )}
    >
      <div className='flex flex-wrap items-center justify-between border-b border-border/50 dark:border-white/[0.06]'>
        <div className='flex flex-wrap items-center gap-4 px-4 py-2 max-md:gap-2'>
          <h2 className='text-sm font-semibold max-md:w-full'>使用统计</h2>
          {dimensions.length > 1 ? (
            <div
              role='group'
              aria-label='统计维度'
              className='inline-flex rounded-md border bg-muted/30 p-0.5'
            >
              {dimensions.map((dim) => (
                <ToggleChip
                  key={dim}
                  active={activeDimension === dim}
                  onClick={() => changeDimension(dim)}
                  onMouseEnter={() => prefetchStats(range, dim)}
                  onFocus={() => prefetchStats(range, dim)}
                >
                  {dimensionLabels?.[dim] ?? DIMENSION_LABELS[dim]}
                </ToggleChip>
              ))}
            </div>
          ) : null}
          {visible.length > 1 ? (
            <div
              role='group'
              aria-label='展示模式'
              className='inline-flex rounded-md border bg-muted/30 p-0.5'
            >
              <ToggleChip
                active={chartMode === 'overlay'}
                onClick={() => setChartMode('overlay')}
              >
                对比
              </ToggleChip>
              <ToggleChip
                active={chartMode === 'stacked'}
                onClick={() => setChartMode('stacked')}
              >
                堆叠
              </ToggleChip>
            </div>
          ) : null}
          {visible.length > 0 ? (
            <div
              role='group'
              aria-label='视图'
              className='inline-flex rounded-md border bg-muted/30 p-0.5'
            >
              <ToggleChip
                active={viewMode === 'chart'}
                onClick={() => setViewMode('chart')}
              >
                图表
              </ToggleChip>
              <ToggleChip
                active={viewMode === 'table'}
                onClick={() => setViewMode('table')}
              >
                数据表
              </ToggleChip>
            </div>
          ) : null}
        </div>
        <div
          role='group'
          aria-label='时间范围'
          className='flex flex-wrap items-center border-t border-border/50 max-md:w-full sm:border-t-0 sm:border-l dark:border-white/[0.06] max-md:[&>button]:flex-auto max-md:[&>button]:px-2'
        >
          {STATS_RANGES.map((option) => (
            <button
              key={option.id}
              type='button'
              data-active={range === option.id}
              aria-pressed={range === option.id}
              onClick={() => changeRange(option.id)}
              onMouseEnter={() => prefetchStats(option.id, activeDimension)}
              onFocus={() => prefetchStats(option.id, activeDimension)}
              className={cn(
                COARSE_TAP,
                'min-h-6 cursor-pointer px-3 py-1.5 text-xs font-medium transition-colors',
                'border-l border-border/50 first:border-l-0 dark:border-white/[0.06]',
                'hover:bg-muted/50 dark:hover:bg-white/[0.03]',
                'data-[active=true]:bg-primary/10 data-[active=true]:text-primary'
              )}
            >
              {option.label}
            </button>
          ))}
        </div>
      </div>

      <div
        role='group'
        aria-label='统计指标'
        className='grid grid-cols-1 divide-y border-b border-border/50 max-md:grid-cols-3 max-md:divide-x max-md:divide-y-0 sm:grid-cols-3 sm:divide-x sm:divide-y-0 dark:border-white/[0.06]'
      >
        {METRIC_TABS.map((tab) => {
          const total = visible.reduce(
            (sum, s) => sum + (totalsOf(s)?.[tab.id] ?? 0),
            0
          )
          return (
            <button
              key={tab.id}
              type='button'
              data-active={metric === tab.id}
              aria-pressed={metric === tab.id}
              onClick={() => setMetric(tab.id)}
              className={cn(
                'flex min-w-0 cursor-pointer flex-col items-start gap-0.5 px-4 py-2 transition-colors max-md:px-2.5 max-md:text-start',
                'hover:bg-muted/30 dark:hover:bg-white/[0.02]',
                'data-[active=true]:bg-muted/50 dark:data-[active=true]:bg-white/[0.04]'
              )}
            >
              <span className='text-[10px] tracking-wide text-muted-foreground uppercase'>
                {tab.label}
              </span>
              <span className='text-base font-bold tabular-nums'>
                {awaitingSelection ? '—' : formatMetric(tab.id, total)}
              </span>
            </button>
          )
        })}
      </div>

      <div ref={chartWrapperRef} className='px-4 py-2'>
        {awaitingSelection ? (
          <div role='status' aria-busy='true' aria-label='加载图表'>
            <ChartSkeleton height={chartHeight} showTabs={false} />
          </div>
        ) : failed || series.length === 0 || visibleTotal === 0 ? (
          <div
            className={cn(
              'grid place-items-center text-sm',
              failed ? 'text-destructive' : 'text-muted-foreground'
            )}
            style={{ height: chartHeight }}
          >
            {failed
              ? '获取统计数据失败'
              : series.length === 0
                ? '暂无统计数据'
                : '当前显示的系列在所选时段内此指标为 0'}
          </div>
        ) : viewMode === 'table' ? (
          <Suspense fallback={null}>
            <LazyChartTable
              caption={`${dimLabel}统计表`}
              maxHeight={chartHeight}
              columns={visible.map(seriesLabel)}
              dataKeys={visible.map((s) => s.dataKey)}
              rows={data?.metrics[metric] ?? []}
              formatTime={(d) => formatBucketTitle(d, resolution, tz)}
              formatValue={(v) => formatMetric(metric, v)}
            />
          </Suspense>
        ) : (
          <AsyncStatisticsAreaChart
            ariaLabel={`${dimLabel}统计图`}
            chartHeight={chartHeight}
            rows={data?.metrics[metric] ?? []}
            series={series}
            drawOrder={drawOrder}
            byDataKey={byDataKey}
            metric={metric}
            chartMode={chartMode}
            resolution={resolution}
            tz={tz}
            activeDimension={activeDimension}
            tooltipScrollRef={tooltipScrollRef}
            seriesLabel={seriesLabel}
            formatMetric={formatMetric}
          />
        )}
        {partialNote ? (
          <p className='pt-2 text-xs text-muted-foreground'>{partialNote}</p>
        ) : null}
        {stats.error && data ? (
          <p className='pt-2 text-xs text-destructive'>获取统计数据失败</p>
        ) : null}
      </div>

      {enableFilter ? (
        <div className='space-y-1.5 px-4 pb-2'>
          <div
            role='group'
            aria-label='图例批量操作'
            className='flex flex-wrap items-center justify-end gap-x-2 gap-y-0.5'
          >
            {(
              [
                ['全选', allVisible, () => setHidden(new Set())],
                ['仅保留一项', oneVisible, keepFirstWithUsage],
              ] as const
            ).map(([label, disabled, onClick]) => (
              <button
                key={label}
                type='button'
                disabled={disabled}
                onClick={onClick}
                className={cn(
                  COARSE_TAP,
                  'min-h-6 cursor-pointer rounded px-2 py-0.5 text-[10px] whitespace-nowrap transition-colors',
                  disabled
                    ? 'cursor-not-allowed text-muted-foreground/50'
                    : 'text-primary hover:bg-primary/10 hover:text-primary/80'
                )}
              >
                {label}
              </button>
            ))}
          </div>
          <div className='max-h-[72px] overflow-y-auto max-md:max-h-none'>
            <div
              role='group'
              aria-label='图例系列筛选'
              className='flex flex-wrap justify-center gap-1.5'
            >
              {series.map((s, index) => {
                if (!hasUsage(s)) return null
                const selected = !hidden.has(s.id)
                return (
                  <button
                    key={s.id}
                    type='button'
                    aria-pressed={selected}
                    onClick={() => toggleSeries(s.id)}
                    className={cn(
                      COARSE_TAP,
                      'flex cursor-pointer items-center gap-1.5 rounded-md px-2 py-1 text-xs transition-all',
                      selected
                        ? 'bg-muted/50 ring-1 ring-border'
                        : 'bg-muted/10 opacity-50 hover:opacity-75'
                    )}
                  >
                    <div
                      className='h-2 w-2 flex-shrink-0 rounded-full'
                      style={{ backgroundColor: seriesColor(index) }}
                    />
                    <SeriesName
                      series={s}
                      dimension={activeDimension}
                      className='max-w-[80px] truncate font-medium max-md:max-w-[40vw]'
                    />
                    <span className='text-muted-foreground'>
                      {formatMetric(metric, totalsOf(s)?.[metric] ?? 0)}
                    </span>
                  </button>
                )
              })}
            </div>
          </div>
        </div>
      ) : null}
    </BentoCard>
  )
}

function ToggleChip({
  active,
  onClick,
  onMouseEnter,
  onFocus,
  children,
}: {
  active: boolean
  onClick: () => void
  onMouseEnter?: () => void
  onFocus?: () => void
  children: string
}) {
  return (
    <button
      type='button'
      data-active={active}
      aria-pressed={active}
      onClick={onClick}
      onMouseEnter={onMouseEnter}
      onFocus={onFocus}
      className={cn(
        COARSE_TAP,
        'min-h-6 cursor-pointer rounded px-2 py-0.5 text-[10px] text-muted-foreground transition-colors hover:text-foreground data-[active=true]:bg-background data-[active=true]:text-foreground data-[active=true]:shadow-sm'
      )}
    >
      {children}
    </button>
  )
}
