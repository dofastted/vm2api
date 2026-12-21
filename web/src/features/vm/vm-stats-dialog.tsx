import type { ReactNode } from 'react'
import { useQuery } from '@tanstack/react-query'
import type { UsageAccountRow } from '@/types/panel-usage'
import type {
  Vm,
  VmBillingPeriod,
  VmClosedWindow,
  VmDetailPayload,
  VmUsageStatsRank,
} from '@/types/panel-vm'
import {
  BarChart3,
  Calculator,
  ClipboardList,
  Clock,
  Coins,
  Gauge,
  History,
  Hourglass,
  Timer,
  TrendingUp,
  Zap,
} from 'lucide-react'
import {
  Area,
  CartesianGrid,
  ComposedChart,
  Line,
  Pie,
  PieChart,
  ResponsiveContainer,
  Tooltip as ChartTooltip,
  XAxis,
  YAxis,
} from 'recharts'
import { fmtResetClock, resetCountdown } from '@/lib/fable-status'
import { fmtMs, fmtNum, fmtUsd } from '@/lib/format'
import { cn } from '@/lib/utils'
import { isCodexVm } from '@/lib/vm-kind'
import { accountStatus, vmRunning } from '@/lib/vm-status'
import {
  fmtHitPct,
  fmtWindowSpan,
  usageAccountForVm,
  vmTodayStats,
  vmWeekOutcome,
  vmWindowCosts,
} from '@/lib/vm-usage'
import { useNow } from '@/hooks/use-now'
import { Skeleton } from '@/components/ui/skeleton'
import { StatusMark } from '@/components/status-mark'
import { CredentialLifecyclePanel } from '@/features/vm/credential-lifecycle-panel'
import { VmCostByModel } from '@/features/vm/detail-cost-by-model'
import { OpenaiWindowStats, periodOf } from '@/features/vm/detail-overview-tab'
import { VmLifetimeMetric } from '@/features/vm/detail-section-primitives'
import { vmTodayCounts } from '@/features/vm/detail-today'
import { riskFg, UsageMeter } from '@/features/vm/usage-meter'
import {
  ClaudeQuotaObservations,
  VmQuotaActions,
} from '@/features/vm/usage-windows'
import { codexWindowMode, vmWindows } from '@/features/vm/vm-rack-model'
import {
  geminiSharedWindows,
  geminiSampleTime,
  geminiSnapshotStale,
  fmtClock,
  vmStatsDetailQueryOptions,
  projectionView,
  summarizeUsageStats,
  type StatsDayPoint,
} from '@/features/vm/vm-stats-model'
import { VmDialog } from './vm-dialog'

/** tokens 量级大，K / M / B 缩写比千分位好读。 */
export function fmtTokens(n: number): string {
  if (n >= 1e9) return `${(n / 1e9).toFixed(2)}B`
  if (n >= 1e6) return `${(n / 1e6).toFixed(2)}M`
  if (n >= 1e3) return `${(n / 1e3).toFixed(2)}K`
  return fmtNum(n)
}

const PALETTE = [
  'var(--chart-1)',
  'var(--chart-2)',
  'var(--chart-3)',
  'var(--chart-4)',
  'var(--chart-5)',
  'oklch(0.66 0.12 200)',
  'oklch(0.62 0.13 290)',
  'oklch(0.7 0.1 130)',
]

const ACCENT = {
  emerald: {
    card: 'border-emerald-500/30 from-emerald-500/12',
    icon: 'bg-emerald-500/15 text-emerald-600 dark:text-emerald-400',
  },
  blue: {
    card: 'border-blue-500/30 from-blue-500/12',
    icon: 'bg-blue-500/15 text-blue-600 dark:text-blue-400',
  },
  amber: {
    card: 'border-amber-500/30 from-amber-500/12',
    icon: 'bg-amber-500/15 text-amber-600 dark:text-amber-400',
  },
  purple: {
    card: 'border-purple-500/30 from-purple-500/12',
    icon: 'bg-purple-500/15 text-purple-600 dark:text-purple-400',
  },
} as const

/** 顶部四张渐变指标卡：大数字 + 一行口径说明。 */
export function MetricCard({
  accent,
  icon,
  label,
  value,
  hint,
}: {
  accent: keyof typeof ACCENT
  icon: ReactNode
  label: string
  value: string
  hint: string
}) {
  const tone = ACCENT[accent]
  return (
    <div
      className={cn(
        'min-w-0 rounded-xl border bg-gradient-to-br to-transparent p-3.5',
        tone.card
      )}
    >
      <div className='mb-1.5 flex items-center justify-between gap-2'>
        <span className='truncate text-xs font-medium text-muted-foreground'>
          {label}
        </span>
        <span className={cn('rounded-lg p-1.5 [&_svg]:size-4', tone.icon)}>
          {icon}
        </span>
      </div>
      <p className='truncate text-2xl leading-tight font-bold tabular-nums'>
        {value}
      </p>
      <p className='mt-1 truncate text-[11px] text-muted-foreground'>{hint}</p>
    </div>
  )
}

/** 带彩色图标头的信息卡，行内左标签右数值。 */
export function InfoCard({
  tone,
  icon,
  title,
  rows,
}: {
  tone: string
  icon: ReactNode
  title: string
  rows: { label: string; value: ReactNode; strong?: string }[]
}) {
  return (
    <section className='min-w-0 rounded-xl border bg-card p-3.5'>
      <div className='mb-2.5 flex items-center gap-2'>
        <span className={cn('rounded-lg p-1.5 [&_svg]:size-4', tone)}>
          {icon}
        </span>
        <h3 className='text-sm font-semibold'>{title}</h3>
      </div>
      <dl className='space-y-1.5'>
        {rows.map((row) => (
          <div
            key={row.label}
            className='flex items-center justify-between gap-3'
          >
            <dt className='text-xs text-muted-foreground'>{row.label}</dt>
            <dd
              className={cn(
                'truncate text-sm font-semibold tabular-nums',
                row.strong
              )}
            >
              {row.value}
            </dd>
          </div>
        ))}
      </dl>
    </section>
  )
}

export function ChartCard({
  title,
  meta,
  children,
}: {
  title: string
  meta?: string
  children: ReactNode
}) {
  return (
    <section className='min-w-0 rounded-xl border bg-card p-3.5'>
      <div className='mb-3 flex items-baseline justify-between gap-2'>
        <h3 className='text-sm font-semibold'>{title}</h3>
        {meta ? (
          <span className='text-[11px] text-muted-foreground'>{meta}</span>
        ) : null}
      </div>
      {children}
    </section>
  )
}

function TrendTip({
  active,
  payload,
}: {
  active?: boolean
  payload?: { payload: StatsDayPoint }[]
}) {
  const p = active ? payload?.[0]?.payload : undefined
  if (!p) return null
  return (
    <div className='rounded-lg border bg-popover px-3 py-2 text-xs text-popover-foreground shadow-md'>
      <div className='font-medium'>{p.day}</div>
      <dl className='mt-1.5 space-y-0.5 tabular-nums'>
        <div className='flex justify-between gap-4'>
          <dt className='text-muted-foreground'>费用</dt>
          <dd className='font-medium'>{fmtUsd(p.total_cost, 2)}</dd>
        </div>
        <div className='flex justify-between gap-4'>
          <dt className='text-muted-foreground'>请求</dt>
          <dd className='font-medium'>{fmtNum(p.requests)}</dd>
        </div>
        {p.errors > 0 ? (
          <div className='flex justify-between gap-4'>
            <dt className='text-muted-foreground'>错误</dt>
            <dd className='font-medium' style={{ color: 'var(--status-bad)' }}>
              {fmtNum(p.errors)}
            </dd>
          </div>
        ) : null}
        <div className='flex justify-between gap-4'>
          <dt className='text-muted-foreground'>Tokens</dt>
          <dd>{fmtTokens(p.input_tokens + p.output_tokens)}</dd>
        </div>
      </dl>
    </div>
  )
}

/** 双轴趋势：面积是费用（左轴），折线是请求数（右轴）。 */
export function TrendChart({
  points,
  requestsOnly = false,
}: {
  points: StatsDayPoint[]
  requestsOnly?: boolean
}) {
  return (
    <div className='h-60'>
      <ResponsiveContainer width='100%' height='100%'>
        <ComposedChart
          data={points}
          margin={{ top: 6, right: 4, bottom: 0, left: 0 }}
        >
          <defs>
            <linearGradient
              id={requestsOnly ? 'vm-stats-week' : 'vm-stats-cost'}
              x1='0'
              y1='0'
              x2='0'
              y2='1'
            >
              <stop offset='0%' stopColor='var(--chart-2)' stopOpacity={0.35} />
              <stop offset='100%' stopColor='var(--chart-2)' stopOpacity={0} />
            </linearGradient>
          </defs>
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
            tick={{ fontSize: 10.5, fill: 'var(--muted-foreground)' }}
          />
          <YAxis
            hide={requestsOnly}
            yAxisId='cost'
            tickLine={false}
            axisLine={false}
            width={44}
            tickFormatter={(v: number) => fmtUsd(v, v >= 10 ? 0 : 2)}
            tick={{ fontSize: 10.5, fill: 'var(--chart-2)' }}
          />
          <YAxis
            yAxisId='req'
            orientation='right'
            allowDecimals={false}
            tickLine={false}
            axisLine={false}
            width={40}
            tickFormatter={(v: number) => fmtNum(v)}
            tick={{ fontSize: 10.5, fill: 'var(--chart-4)' }}
          />
          <ChartTooltip
            content={<TrendTip />}
            cursor={{ stroke: 'var(--border)' }}
            isAnimationActive={false}
          />
          <Area
            hide={requestsOnly}
            yAxisId='cost'
            type='linear'
            dataKey='total_cost'
            name='费用'
            stroke='var(--chart-2)'
            strokeWidth={2}
            fill='url(#vm-stats-cost)'
            dot={false}
            isAnimationActive={false}
          />
          <Line
            yAxisId='req'
            type='linear'
            dataKey='requests'
            name='请求'
            stroke='var(--chart-4)'
            strokeWidth={2}
            dot={false}
            isAnimationActive={false}
          />
        </ComposedChart>
      </ResponsiveContainer>
      <div className='-mt-1 flex justify-center gap-4 text-[11px] text-muted-foreground'>
        {!requestsOnly && (
          <span className='inline-flex items-center gap-1.5'>
            <span
              className='size-2 rounded-full'
              style={{ background: 'var(--chart-2)' }}
            />
            费用 (USD)
          </span>
        )}
        <span className='inline-flex items-center gap-1.5'>
          <span
            className='size-2 rounded-full'
            style={{ background: 'var(--chart-4)' }}
          />
          请求
        </span>
      </div>
    </div>
  )
}

/** 环形图 + 右侧明细表：占比按请求数，表里同时给 tokens 与费用。 */
export function DistributionChart({
  rows,
  empty,
}: {
  rows: VmUsageStatsRank[]
  empty: string
}) {
  const total = rows.reduce((n, r) => n + r.requests, 0)
  if (total === 0) {
    return (
      <div className='grid h-32 place-items-center text-sm text-muted-foreground'>
        {empty}
      </div>
    )
  }
  const data = rows.map((r, i) => ({
    ...r,
    fill: PALETTE[i % PALETTE.length],
  }))
  return (
    <div className='grid items-center gap-3 md:grid-cols-[10rem_1fr]'>
      <div className='mx-auto h-40 w-40'>
        <ResponsiveContainer width='100%' height='100%'>
          <PieChart>
            <Pie
              data={data}
              dataKey='requests'
              nameKey='name'
              innerRadius='58%'
              outerRadius='92%'
              paddingAngle={1.5}
              stroke='var(--card)'
              strokeWidth={2}
              isAnimationActive={false}
            />
            <ChartTooltip
              isAnimationActive={false}
              formatter={(v, _n, item) => [
                `${fmtNum(Number(v))} 次 · ${((Number(v) / total) * 100).toFixed(1)}%`,
                String(item?.payload?.name ?? ''),
              ]}
              contentStyle={{
                fontSize: 12,
                borderRadius: 8,
                background: 'var(--popover)',
                border: '1px solid var(--border)',
                color: 'var(--popover-foreground)',
              }}
            />
          </PieChart>
        </ResponsiveContainer>
      </div>
      <div className='min-w-0 overflow-x-auto overscroll-y-auto'>
        <table className='w-full text-xs'>
          <thead>
            <tr className='text-muted-foreground'>
              <th className='pb-1.5 text-left font-medium'>名称</th>
              <th className='pb-1.5 text-right font-medium'>请求</th>
              <th className='pb-1.5 text-right font-medium'>Tokens</th>
              <th className='pb-1.5 text-right font-medium'>费用</th>
              <th className='pb-1.5 text-right font-medium'>占比</th>
            </tr>
          </thead>
          <tbody className='tabular-nums'>
            {data.map((r) => (
              <tr key={r.name} className='border-t border-border/50'>
                <td className='max-w-[14rem] py-1'>
                  <span className='flex items-center gap-1.5'>
                    <span
                      className='size-2 shrink-0 rounded-full'
                      style={{ background: r.fill }}
                    />
                    <span className='truncate' title={r.name}>
                      {r.name}
                    </span>
                  </span>
                </td>
                <td className='py-1 text-right'>{fmtNum(r.requests)}</td>
                <td className='py-1 text-right'>{fmtTokens(r.tokens)}</td>
                <td className='py-1 text-right'>{fmtUsd(r.total_cost, 2)}</td>
                <td className='py-1 text-right text-muted-foreground'>
                  {((r.requests / total) * 100).toFixed(1)}%
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>
    </div>
  )
}

/** 入站路径分布：横向条比表格更容易一眼看出主次。 */
export function EndpointBars({ rows }: { rows: VmUsageStatsRank[] }) {
  const max = Math.max(1, ...rows.map((r) => r.requests))
  if (!rows.length) {
    return (
      <div className='grid h-20 place-items-center text-sm text-muted-foreground'>
        暂无请求
      </div>
    )
  }
  return (
    <ul className='space-y-2'>
      {rows.map((r, i) => (
        <li key={r.name} className='min-w-0'>
          <div className='mb-0.5 flex items-baseline justify-between gap-2 text-xs'>
            <span className='truncate font-mono' title={r.name}>
              {r.name}
            </span>
            <span className='shrink-0 text-muted-foreground tabular-nums'>
              {fmtNum(r.requests)} 次 · {fmtUsd(r.total_cost, 2)}
            </span>
          </div>
          <div className='h-1.5 overflow-hidden rounded-full bg-muted'>
            <div
              className='h-full rounded-full'
              style={{
                width: `${Math.max(2, (r.requests / max) * 100)}%`,
                background: PALETTE[i % PALETTE.length],
              }}
            />
          </div>
        </li>
      ))}
    </ul>
  )
}

type WindowCell = {
  key: string
  label: string
  /** 已用百分比 0–100；未探测为 null。 */
  pct: number | null
  /** 起止或重置时刻。 */
  when: string
  cost: number | null
  requests: number | null
  tokens: number | null
}

const periodTokens = (p: VmBillingPeriod) =>
  p.input_tokens +
  p.output_tokens +
  p.cache_read_tokens +
  p.cache_creation_tokens

/** 窗口一格：标签 · 已用% / 占用条 / 起止或重置 / 花费 · 请求 · tokens。 */
function WindowLine({ cell }: { cell: WindowCell }) {
  const { pct } = cell
  const nums = [
    cell.cost == null ? '—' : fmtUsd(cell.cost, 2),
    cell.requests == null ? null : `${fmtNum(cell.requests)} req`,
    cell.tokens == null ? null : `${fmtTokens(cell.tokens)} tok`,
  ].filter(Boolean)
  return (
    <div className='min-w-0 space-y-1'>
      <div className='flex items-baseline justify-between gap-2'>
        <span className='text-xs font-medium text-muted-foreground'>
          {cell.label}
        </span>
        <span
          className={cn(
            'font-mono text-sm font-semibold tabular-nums',
            pct == null ? 'text-[color:var(--text-tertiary)]' : riskFg(pct)
          )}
        >
          {pct == null ? '—' : `${pct.toFixed(0)}%`}
        </span>
      </div>
      {pct == null ? (
        <div
          className='h-[5px] w-full rounded-full track-recessed'
          aria-hidden='true'
        />
      ) : (
        <UsageMeter value={pct} size='sm' ticks={false} />
      )}
      <div className='truncate text-[11px] text-muted-foreground tabular-nums'>
        {cell.when}
      </div>
      <div className='truncate font-mono text-[11px] tabular-nums'>
        {nums.join(' · ')}
      </div>
    </div>
  )
}

function WindowCard({
  tone,
  icon,
  title,
  meta,
  children,
}: {
  tone: string
  icon: ReactNode
  title: string
  meta?: string
  children: ReactNode
}) {
  return (
    <section className='flex min-w-0 flex-col rounded-xl border bg-card p-3.5'>
      <div className='mb-3 flex items-center gap-2'>
        <span className={cn('rounded-lg p-1.5 [&_svg]:size-4', tone)}>
          {icon}
        </span>
        <h3 className='text-sm font-semibold'>{title}</h3>
        {meta ? (
          <span className='ms-auto text-[11px] text-muted-foreground'>
            {meta}
          </span>
        ) : null}
      </div>
      <div className='flex flex-1 flex-col gap-3'>{children}</div>
    </section>
  )
}

function closedCell(label: string, w: VmClosedWindow | null | undefined) {
  if (!w) return null
  return {
    key: label,
    label,
    pct: w.used_ratio * 100,
    when: fmtWindowSpan(w.start, w.end),
    cost: w.total_cost,
    requests: w.requests,
    tokens: w.tokens,
  } satisfies WindowCell
}

/** 上个窗口靠后端在窗口翻转时归档，翻转前没有记录。 */
function QuotaWindows({
  vm,
  stale,
  accounts,
  billing,
  loading,
}: {
  vm: Vm
  stale: boolean
  accounts?: UsageAccountRow[]
  billing: VmDetailPayload['billing']
  loading: boolean
}) {
  const now = useNow()
  const hasToken = Boolean(vm.has_token)
  const account = vm.gemini && usageAccountForVm(vm, accounts)
  const fallback = vm.gemini
    ? {
        h5: account?.window_5h_cost ?? vm.window_5h_cost ?? null,
        d7: account?.window_7d_cost ?? vm.window_7d_cost ?? null,
      }
    : vmWindowCosts(vm, accounts)
  const windows = vm.gemini
    ? geminiSharedWindows(vm.gemini, now, stale)
    : vmWindows(vm, now)
  const sampled =
    vm.gemini && windows.length ? geminiSampleTime(vm.gemini) : null
  const live: Record<string, VmBillingPeriod | null | undefined> = {
    '5h': billing?.window_5h,
    '7d': billing?.window_7d,
  }
  const current: WindowCell[] = windows.map((w) => {
    const period = live[w.key]
    const clock = hasToken ? fmtResetClock(w.reset) : null
    const left = hasToken ? resetCountdown(w.reset, now) : null
    return {
      key: w.key,
      label: w.label,
      pct: w.pct,
      when:
        w.note ??
        (clock ? `重置 ${clock}${left ? ` · ${left}` : ''}` : '无重置时间'),
      cost:
        w.key === 'fable'
          ? Number(vm.window_fable_cost) || 0
          : (period?.total_cost ??
            (w.key === '5h' ? fallback.h5 : w.key === '7d' ? fallback.d7 : 0)),
      requests: period ? period.requests : null,
      tokens: period ? periodTokens(period) : null,
    }
  })
  const weeklyOnly = codexWindowMode(vm) === 'weekly_only'
  const prev = [
    ['5H', billing?.prev_window_5h],
    ['7D', billing?.prev_window_7d],
  ] as const
  const proj = weeklyOnly
    ? null
    : projectionView(
        billing?.window_5h_projection,
        vm.estimate_5h,
        Boolean(billing?.prev_window_5h)
      )
  const spent5 = live['5h']?.total_cost ?? fallback.h5

  return (
    <div
      className={cn(
        'grid gap-3',
        weeklyOnly ? 'lg:grid-cols-2' : 'lg:grid-cols-3'
      )}
    >
      <WindowCard
        tone='bg-slate-500/15 text-slate-600 dark:text-slate-300'
        icon={<History />}
        title='上个窗口'
        meta='结束时已用'
      >
        {loading ? (
          <Skeleton className='h-32 rounded-lg' />
        ) : (
          prev.map(([label, record]) => {
            const cell = closedCell(label, record)
            if (cell) return <WindowLine key={cell.key} cell={cell} />
            if (weeklyOnly && label === '5H') return null
            return (
              <div key={label} className='min-w-0 space-y-1'>
                <span className='text-xs font-medium text-muted-foreground'>
                  {label}
                </span>
                <p className='text-[11px] text-muted-foreground'>
                  暂无记录 · 窗口翻转后开始记录
                </p>
              </div>
            )
          })
        )}
      </WindowCard>

      <WindowCard
        tone='bg-sky-500/15 text-sky-600 dark:text-sky-400'
        icon={<Timer />}
        title='当前窗口'
        meta='官方价'
      >
        {sampled != null ? (
          <p className='text-xs text-muted-foreground'>
            最近采样 {fmtClock(sampled)}
          </p>
        ) : null}
        {current.length ? (
          current.map((cell) => <WindowLine key={cell.key} cell={cell} />)
        ) : (
          <p className='text-xs text-muted-foreground'>
            API Key 按量计费 · 无订阅窗口
          </p>
        )}
        <div className='mt-auto'>
          <ClaudeQuotaObservations vm={vm} now={now} />
          <VmQuotaActions vm={vm} now={now} />
        </div>
      </WindowCard>

      {proj && (
        <WindowCard
          tone='bg-emerald-500/15 text-emerald-600 dark:text-emerald-400'
          icon={<Hourglass />}
          title='预计剩余 5H 额度'
        >
          {loading ? (
            <Skeleton className='h-32 rounded-lg' />
          ) : (
            <>
              <div>
                <p
                  className={cn(
                    'text-2xl leading-tight font-bold tabular-nums',
                    proj.remaining == null &&
                      'text-[color:var(--text-tertiary)]'
                  )}
                >
                  {proj.remaining == null ? '—' : fmtUsd(proj.remaining, 2)}
                </p>
                <p className='mt-1 text-[11px] text-muted-foreground'>
                  {proj.basis}
                </p>
              </div>
              <dl className='space-y-1.5 text-xs'>
                <div className='flex justify-between gap-3'>
                  <dt className='text-muted-foreground'>本窗口已花</dt>
                  <dd className='font-mono tabular-nums'>
                    {spent5 == null ? '—' : fmtUsd(spent5, 2)}
                  </dd>
                </div>
                <div className='flex justify-between gap-3'>
                  <dt className='text-muted-foreground'>窗口总额度</dt>
                  <dd className='font-mono tabular-nums'>
                    {proj.total == null ? '—' : `≈ ${fmtUsd(proj.total, 2)}`}
                  </dd>
                </div>
              </dl>
              <p className='mt-auto text-[11px] text-[color:var(--text-tertiary)]'>
                按官方价估算；账号在网关外使用会偏低
              </p>
            </>
          )}
        </WindowCard>
      )}
    </div>
  )
}

export function StatsBody({
  vm: slot,
  accounts,
  stale = Boolean(slot.gemini && geminiSnapshotStale(slot.gemini)),
}: {
  vm: Vm
  accounts?: UsageAccountRow[]
  stale?: boolean
}) {
  const detail = useQuery(
    vmStatsDetailQueryOptions(slot.id, Boolean(slot.gemini))
  )
  const vm = slot.gemini ? slot : (detail.data?.vm ?? slot)
  const billing = detail.data?.billing
  const usage = billing?.usage_stats ?? null
  const view = summarizeUsageStats(usage)
  const todayCounts = vmTodayCounts(vm, billing)
  const todayPeriod = periodOf(billing, 'today')
  const today = vmTodayStats(
    vm.gemini
      ? vm
      : {
          ...vm,
          today_requests: todayCounts.requests,
          today_input_tokens: todayCounts.input,
          today_output_tokens: todayCounts.output,
          today_cache_read_tokens:
            vm.today_cache_read_tokens ?? todayPeriod?.read,
          today_cache_creation_tokens:
            vm.today_cache_creation_tokens ?? todayPeriod?.write,
          today_cost: vm.today_cost ?? todayPeriod?.cost,
        },
    accounts
  )
  const lifecycle = detail.data?.credential_lifecycle ?? vm.credential_lifecycle
  const week = vmWeekOutcome(vm, accounts)
  const period = billing?.today as Partial<VmBillingPeriod> | undefined
  const source = usageAccountForVm(vm, accounts) ?? vm
  const cost = source.today_cost ?? period?.total_cost
  const req = source.today_requests ?? period?.requests
  const input = source.today_input_tokens ?? period?.input_tokens
  const read = source.today_cache_read_tokens ?? period?.cache_read_tokens
  const write =
    source.today_cache_creation_tokens ?? period?.cache_creation_tokens
  const total =
    typeof source.today_tokens === 'number' ? source.today_tokens : null
  const output =
    source.today_output_tokens ??
    period?.output_tokens ??
    (total != null && input != null && read != null && write != null
      ? Math.max(0, total - input - read - write)
      : null)
  const tokens =
    total ??
    (input != null && output != null && read != null && write != null
      ? input + output + read + write
      : null)
  const count = (value: number | null | undefined) =>
    value == null ? '未提供' : fmtNum(value)
  const todayCard = (
    <InfoCard
      tone='bg-cyan-500/15 text-cyan-600 dark:text-cyan-400'
      icon={<Clock />}
      title='今日概览'
      rows={[
        {
          label: '费用',
          value: cost == null ? '未提供' : fmtUsd(today.today, 2),
        },
        { label: '请求', value: count(req) },
        {
          label: 'Tokens',
          value: tokens == null ? '未提供' : fmtTokens(tokens),
        },
        ...(!vm.gemini
          ? [
              {
                label: '入 / 出',
                value: `${count(input)} / ${count(output)}`,
              },
              {
                label: '缓存 读 / 写',
                value: `${count(read)} / ${count(write)}`,
              },
            ]
          : []),
        {
          label: '缓存命中',
          value:
            read == null || input == null ? '未提供' : fmtHitPct(today.hit),
        },
      ]}
    />
  )

  return (
    <div className='space-y-3 pb-1'>
      <div className='flex flex-wrap items-center justify-between gap-3 rounded-xl border border-primary/25 bg-gradient-to-r from-primary/10 to-transparent p-3'>
        <div className='flex min-w-0 items-center gap-3'>
          <span className='grid size-10 shrink-0 place-items-center rounded-lg bg-primary text-primary-foreground'>
            <BarChart3 className='size-5' />
          </span>
          <div className='min-w-0'>
            <div className='flex min-w-0 items-center gap-1.5'>
              <span className='text-xs text-muted-foreground'>
                近 {usage?.days ?? 30} 天用量 · 官方价
              </span>
            </div>
          </div>
        </div>
        <div className='flex shrink-0 items-center gap-1.5'>
          <StatusMark tone={accountStatus(vm)} variant='pill' />
          <span className='text-xs text-muted-foreground'>
            {vm.gemini
              ? vm.gemini.runtime_ready
                ? '已预热'
                : '宿主机'
              : vmRunning(vm)
                ? '运行'
                : '停止'}
          </span>
        </div>
      </div>

      {(
        vm.gemini
          ? view
          : todayPeriod ||
            vm.today_requests != null ||
            vm.today_input_tokens != null ||
            vm.today_cost != null
      ) ? (
        todayCard
      ) : (
        <p className='text-muted-foreground'>今日用量未提供</p>
      )}
      {view && (
        <ChartCard title='请求趋势' meta='最近 7 个上海自然日'>
          <TrendChart points={view.points.slice(-7)} requestsOnly />
        </ChartCard>
      )}
      {detail.isError && <p role='alert'>VM 统计加载失败</p>}
      {!detail.isLoading && !detail.isError && !view && <p>暂无统计数据</p>}
      <details className='space-y-3' open={vm.gemini ? true : undefined}>
        <summary className='cursor-pointer py-2 font-medium'>
          额度窗口、凭据历史与近 {usage?.days ?? 30} 天统计明细
        </summary>
        <QuotaWindows
          vm={vm}
          stale={stale}
          accounts={accounts}
          billing={billing}
          loading={detail.isLoading}
        />

        <CredentialLifecyclePanel
          lifecycle={lifecycle}
          aggregate={
            detail.data?.credential_aggregate ?? vm.credential_aggregate
          }
          history={detail.data?.credential_history ?? vm.credential_history}
        />

        {vm.gemini ? null : isCodexVm(vm) ? (
          <OpenaiWindowStats vm={vm} lifecycle={lifecycle} billing={billing} />
        ) : (
          <VmLifetimeMetric
            vm={vm}
            lifecycle={lifecycle}
            accounts={accounts}
            label='全生命周期'
            className='rounded-xl border bg-card p-3'
          />
        )}

        {detail.isLoading ? (
          <div className='space-y-3'>
            <div className='grid grid-cols-2 gap-3 lg:grid-cols-4'>
              {[0, 1, 2, 3].map((i) => (
                <Skeleton key={i} className='h-24 rounded-xl' />
              ))}
            </div>
            <Skeleton className='h-64 rounded-xl' />
          </div>
        ) : !view ? null : (
          <>
            <div className='grid grid-cols-2 gap-3 lg:grid-cols-4'>
              <MetricCard
                accent='emerald'
                icon={<Coins />}
                label={`${view.summary.days} 天费用`}
                value={fmtUsd(view.summary.cost, 2)}
                hint={`${view.summary.activeDays} / ${view.summary.days} 天有请求`}
              />
              <MetricCard
                accent='blue'
                icon={<Zap />}
                label={`${view.summary.days} 天请求`}
                value={fmtNum(view.summary.requests)}
                hint={
                  view.summary.requests === 0
                    ? '窗口内无请求'
                    : view.summary.errors > 0
                      ? `含 ${fmtNum(view.summary.errors)} 次失败`
                      : '全部成功'
                }
              />
              <MetricCard
                accent='amber'
                icon={<Calculator />}
                label='日均费用'
                value={fmtUsd(view.summary.avgDailyCost, 2)}
                hint={`按 ${view.summary.activeDays} 个活跃天`}
              />
              <MetricCard
                accent='purple'
                icon={<TrendingUp />}
                label='日均请求'
                value={fmtNum(Math.round(view.summary.avgDailyRequests))}
                hint='活跃天平均'
              />
            </div>

            <div className='grid gap-3 sm:grid-cols-2'>
              <InfoCard
                tone='bg-rose-500/15 text-rose-600 dark:text-rose-400'
                icon={<Gauge />}
                title='性能'
                rows={[
                  {
                    label: '平均响应',
                    value:
                      view.summary.avgMs == null
                        ? '—'
                        : fmtMs(view.summary.avgMs),
                  },
                  {
                    label: '活跃天数',
                    value: `${view.summary.activeDays} / ${view.summary.days}`,
                  },
                ]}
              />
              <InfoCard
                tone='bg-lime-500/15 text-lime-600 dark:text-lime-400'
                icon={<ClipboardList />}
                title='7 天额度窗口请求'
                rows={[
                  {
                    label: '成功',
                    value: week.known ? fmtNum(week.success) : '—',
                    strong: 'text-[color:var(--status-ok)]',
                  },
                  {
                    label: '失败',
                    value: week.known ? fmtNum(week.fail) : '—',
                    strong: 'text-[color:var(--status-bad)]',
                  },
                ]}
              />
            </div>

            <ChartCard
              title='用量趋势'
              meta={`近 ${view.summary.days} 天 · 按上海自然日`}
            >
              <TrendChart points={view.points} />
            </ChartCard>

            <ChartCard title='模型分布' meta='按请求数 · 上游模型'>
              <DistributionChart
                rows={usage?.models ?? []}
                empty='近期没有请求'
              />
            </ChartCard>

            <ChartCard title='入站端点分布' meta='按请求路径'>
              <EndpointBars rows={usage?.endpoints ?? []} />
            </ChartCard>
          </>
        )}
        <VmCostByModel rows={billing?.by_model} compact />
      </details>
    </div>
  )
}

/** 查看近 30 天用量的可视化面板。 */
export function VmStatsDialog({
  vm,
  accounts,
  onOpenChange,
}: {
  vm: Vm | null
  accounts?: UsageAccountRow[]
  onOpenChange: (open: boolean) => void
}) {
  if (!vm) return null
  return (
    <VmDialog
      vm={vm}
      open
      expanded
      title='查看统计'
      onOpenChange={onOpenChange}
    >
      <StatsBody key={vm.id} vm={vm} accounts={accounts} />
    </VmDialog>
  )
}
