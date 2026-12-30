import { useState } from 'react'
import { useQuery } from '@tanstack/react-query'
import type {
  CredentialLifecycleSummary,
  Vm,
  VmBillingModelRow,
  VmDetailPayload,
  VmKernelSnapshot,
  VmProxySnap,
} from '@/types/panel-vm'
import { Activity, TrendingUp } from 'lucide-react'
import type {
  ConcurrencyInfo,
  RpmInfo,
  VmCostSummary,
  WeeklySplitSummary,
} from '@/lib/fable-status'
import { fmtMs, fmtNum, fmtUsd } from '@/lib/format'
import { cn } from '@/lib/utils'
import { fmtHealthPct, healthSummary } from '@/lib/vm-health'
import { isCodexVm } from '@/lib/vm-kind'
import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/card'
import { TabsContent } from '@/components/ui/tabs'
import { CredentialLifecycleStrip } from '@/features/vm/credential-lifecycle-panel'
import { VmCostByModel } from '@/features/vm/detail-cost-by-model'
import { VmCycleComparisonCard } from '@/features/vm/detail-cycle-comparison'
import { VmLifetimeMetric } from '@/features/vm/detail-section-primitives'
import { VmStatusBoard } from '@/features/vm/detail-status-board'
import type { VmTodayCounts } from '@/features/vm/detail-today'
import { VmPersonaEditor } from '@/features/vm/persona-editor'
import { vmHealthQueryOptions, type VmHealthRange } from '@/features/vm/queries'
import { HealthPulse, RATE_FG } from '@/features/vm/vm-brief-parts'
import { codexWindowMode } from '@/features/vm/vm-rack-model'
import { summarizeUsageStats } from '@/features/vm/vm-stats-model'

type VmOverviewTabProps = {
  vm: Vm
  lifecycle?: CredentialLifecycleSummary | null
  kernel?: VmKernelSnapshot | null
  acc: Record<string, unknown>
  proxy: VmProxySnap
  now: number
  cost: VmCostSummary
  split: WeeklySplitSummary | null
  conc: ConcurrencyInfo
  rpm: RpmInfo | null
  today: VmTodayCounts
  costByModel?: VmBillingModelRow[]
  billing?: VmDetailPayload['billing']
}

export function periodOf(
  billing: Record<string, unknown> | null | undefined,
  key: string
) {
  const row = billing?.[key]
  if (!row || typeof row !== 'object') return null
  const src = row as Record<string, unknown>
  return {
    requests: Number(src.requests) || 0,
    input: Number(src.input_tokens) || 0,
    output: Number(src.output_tokens) || 0,
    read: Number(src.cache_read_tokens) || 0,
    write: Number(src.cache_creation_tokens) || 0,
    cost: Number(src.total_cost) || 0,
  }
}

function VmBillingWindowStats({
  billing,
  vm,
  lifecycle,
}: {
  billing?: Record<string, unknown> | null
  vm: Vm
  lifecycle?: CredentialLifecycleSummary | null
}) {
  const weeklyOnly = isCodexVm(vm) && codexWindowMode(vm) === 'weekly_only'
  const windows = [
    { label: '7d', row: periodOf(billing, 'window_7d') },
    { label: '今日', row: periodOf(billing, 'today') },
  ]
  if (!weeklyOnly) {
    windows.unshift({ label: '5h', row: periodOf(billing, 'window_5h') })
  }
  return (
    <Card>
      <CardHeader className='pb-2'>
        <CardTitle className='text-sm'>计费窗口</CardTitle>
        <p className='text-xs text-muted-foreground'>
          实扣 · {weeklyOnly ? null : '5 小时、'}7 天、今日和全生命周期
        </p>
      </CardHeader>
      <CardContent
        className={
          weeklyOnly ? 'grid gap-3 sm:grid-cols-3' : 'grid gap-3 sm:grid-cols-4'
        }
      >
        {windows.map(({ label, row }) => (
          <div key={label} className='rounded-md border px-3 py-2'>
            <div className='text-xs text-muted-foreground'>{label}</div>
            <div className='mt-1 text-lg font-semibold tabular-nums'>
              {fmtUsd(row?.cost || 0, 2)}
            </div>
            <div className='mt-1 space-y-0.5 font-mono text-[11px] text-muted-foreground tabular-nums'>
              <div>{fmtNum(row?.requests || 0)} req</div>
              <div>
                入 {fmtNum(row?.input || 0)} · 出 {fmtNum(row?.output || 0)}
              </div>
              <div>
                缓存 {fmtNum(row?.read || 0)} / {fmtNum(row?.write || 0)}
              </div>
            </div>
          </div>
        ))}
        <VmLifetimeMetric
          vm={vm}
          lifecycle={lifecycle}
          label='全生命周期'
          className='rounded-md border px-3 py-2'
        />
      </CardContent>
    </Card>
  )
}

/** 24h/7d 请求健康脉搏 + 近 30 天用量趋势概览。 */
function VmOverviewHealthAndTrends({
  vm,
  billing,
  now,
}: {
  vm: Vm
  billing?: VmDetailPayload['billing']
  now: number
}) {
  const [range, setRange] = useState<VmHealthRange>('24h')
  const healthQ = useQuery({
    ...vmHealthQueryOptions(vm.id, range, Boolean(vm.gemini)),
    enabled: Boolean(vm.id),
  })
  const shownRange = healthQ.data?.range ?? range
  const rawBuckets =
    healthQ.data?.buckets ?? (range === '24h' ? vm.health_24h : null)
  const bucketLen = shownRange === '7d' ? 84 : 48
  const hSummary = healthSummary(rawBuckets, bucketLen)
  const topErrors = healthQ.data?.top_errors ?? []
  const trend = summarizeUsageStats(billing?.usage_stats, now)
  const hasTrendData = Boolean(trend && trend.summary.requests > 0)
  const hasHealthData = Boolean(rawBuckets && hSummary.req > 0)

  if (!hasHealthData && !hasTrendData && !topErrors.length) {
    return null
  }

  const maxDayCost = trend
    ? Math.max(0.01, ...trend.points.map((p) => p.total_cost))
    : 1

  return (
    <div className='grid gap-3 lg:grid-cols-2'>
      <section className='rounded-xl border border-border/80 bg-card p-3.5 sm:p-4'>
        <div className='flex items-center justify-between gap-2'>
          <div className='flex items-center gap-2'>
            <Activity
              className='size-4 text-[color:var(--status-ok)]'
              aria-hidden
            />
            <h3 className='text-sm font-semibold'>请求健康脉搏</h3>
          </div>
          <div
            role='group'
            aria-label='概览健康时间范围'
            className='inline-flex overflow-hidden rounded-md border border-border/75 bg-muted/35 p-0.5 text-[11px]'
          >
            {(['24h', '7d'] as const).map((r) => (
              <button
                key={r}
                type='button'
                aria-pressed={range === r}
                onClick={() => setRange(r)}
                className={cn(
                  'rounded px-2 py-0.5 font-medium transition-colors',
                  range === r
                    ? 'bg-background text-foreground shadow-xs'
                    : 'text-muted-foreground hover:text-foreground'
                )}
              >
                {r === '24h' ? '24h' : '近 7 天'}
              </button>
            ))}
          </div>
        </div>

        <div className='mt-3'>
          <HealthPulse raw={rawBuckets} length={bucketLen} height={42} />
          <div className='mt-1 flex justify-between text-[10.5px] text-muted-foreground'>
            <span>{shownRange === '7d' ? '7 天前' : '24h 前'}</span>
            <span>现在</span>
          </div>
        </div>

        <dl className='mt-3 grid grid-cols-3 gap-2 rounded-lg border border-border/60 bg-muted/20 p-2.5 text-xs tabular-nums'>
          <div>
            <dt className='text-[11px] text-muted-foreground'>成功率</dt>
            <dd
              className={cn(
                'mt-0.5 font-mono font-semibold',
                RATE_FG[hSummary.tone]
              )}
            >
              {fmtHealthPct(hSummary.pct)}
            </dd>
          </div>
          <div>
            <dt className='text-[11px] text-muted-foreground'>请求</dt>
            <dd className='mt-0.5 font-mono font-semibold'>
              {fmtNum(hSummary.req)}
            </dd>
          </div>
          <div>
            <dt className='text-[11px] text-muted-foreground'>失败</dt>
            <dd
              className={cn(
                'mt-0.5 font-mono font-semibold',
                hSummary.err > 0 && 'text-[color:var(--status-bad)]'
              )}
            >
              {fmtNum(hSummary.err)}
            </dd>
          </div>
        </dl>

        {topErrors.length > 0 ? (
          <ul className='mt-2.5 space-y-1 text-[11px]'>
            {topErrors.slice(0, 3).map((e) => (
              <li
                key={e.code}
                className='flex items-center justify-between gap-2 rounded border border-border/60 bg-muted/20 px-2 py-1 font-mono'
              >
                <span className='truncate text-muted-foreground'>
                  {e.status && String(e.status) !== e.code
                    ? `${e.status} `
                    : ''}
                  {e.code}
                </span>
                <span className='shrink-0 text-[color:var(--status-bad)] tabular-nums'>
                  {fmtNum(e.count)} 次
                </span>
              </li>
            ))}
          </ul>
        ) : null}
      </section>

      {trend ? (
        <section className='rounded-xl border border-border/80 bg-card p-3.5 sm:p-4'>
          <div className='flex items-center justify-between gap-2'>
            <div className='flex items-center gap-2'>
              <TrendingUp className='size-4 text-primary' aria-hidden />
              <h3 className='text-sm font-semibold'>
                近 {trend.summary.days} 天消费趋势
              </h3>
            </div>
            <span className='text-[11px] text-muted-foreground tabular-nums'>
              活跃 {trend.summary.activeDays}/{trend.summary.days} 天 ·
              按上海自然日
            </span>
          </div>

          <div
            aria-label={`近 ${trend.summary.days} 天每日费用柱状图`}
            className='mt-3 flex h-12 items-end gap-0.5 rounded-md border border-border/50 bg-muted/15 px-1.5 py-1'
          >
            {trend.points.map((pt) => {
              const hPct =
                pt.total_cost > 0
                  ? Math.max(8, Math.round((pt.total_cost / maxDayCost) * 100))
                  : 0
              return (
                <span
                  key={pt.day}
                  title={`${pt.day} · ${fmtUsd(pt.total_cost, 2)} · ${fmtNum(pt.requests)} req`}
                  className='flex h-full flex-1 items-end'
                >
                  <span
                    className={cn(
                      'w-full rounded-t-[2px]',
                      pt.total_cost > 0 ? 'bg-primary/80' : 'bg-muted/40'
                    )}
                    style={{ height: pt.total_cost > 0 ? `${hPct}%` : '2px' }}
                  />
                </span>
              )
            })}
          </div>

          <dl className='mt-3 grid grid-cols-2 gap-2 rounded-lg border border-border/60 bg-muted/20 p-2.5 text-xs tabular-nums sm:grid-cols-4'>
            <div>
              <dt className='text-[11px] text-muted-foreground'>期间费用</dt>
              <dd className='mt-0.5 font-mono font-semibold'>
                {fmtUsd(trend.summary.cost, 2)}
              </dd>
            </div>
            <div>
              <dt className='text-[11px] text-muted-foreground'>活跃日均</dt>
              <dd className='mt-0.5 font-mono font-semibold'>
                {fmtUsd(trend.summary.avgDailyCost, 2)}
              </dd>
            </div>
            <div>
              <dt className='text-[11px] text-muted-foreground'>平均耗时</dt>
              <dd className='mt-0.5 font-mono font-semibold'>
                {trend.summary.avgMs == null ? '—' : fmtMs(trend.summary.avgMs)}
              </dd>
            </div>
            <div>
              <dt className='text-[11px] text-muted-foreground'>峰值日</dt>
              <dd className='mt-0.5 truncate font-mono font-semibold'>
                {trend.summary.highestCost
                  ? `${trend.summary.highestCost.label} · ${fmtUsd(trend.summary.highestCost.total_cost, 2)}`
                  : '—'}
              </dd>
            </div>
          </dl>
        </section>
      ) : null}
    </div>
  )
}

export function VmOverviewTab(props: VmOverviewTabProps) {
  const { vm, lifecycle, kernel, costByModel, billing, now, ...board } = props
  return (
    <TabsContent value='overview' className='space-y-3 pt-3'>
      <VmStatusBoard
        vm={vm}
        lifecycle={lifecycle}
        kernel={kernel}
        billing={billing}
        now={now}
        {...board}
      />
      <VmCycleComparisonCard vm={vm} billing={billing} now={now} />
      <VmOverviewHealthAndTrends vm={vm} billing={billing} now={now} />
      {lifecycle ? (
        <div className='rounded-xl border border-border/80 bg-card px-3.5 py-2.5'>
          <CredentialLifecycleStrip
            lifecycle={lifecycle}
            className='border-t-0 pt-0'
          />
        </div>
      ) : null}
      {!vm.siwc ? (
        <VmBillingWindowStats vm={vm} lifecycle={lifecycle} billing={billing} />
      ) : null}
      <VmCostByModel rows={costByModel} />
      {isCodexVm(vm) ? null : <VmPersonaEditor id={vm.id} vm={vm} />}
    </TabsContent>
  )
}
