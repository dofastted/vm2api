import type { Vm, VmDetailPayload } from '@/types/panel-vm'
import {
  ArrowDownRight,
  ArrowUpRight,
  CalendarClock,
  ChevronDown,
  Clock,
  Database,
  History,
  Minus,
  Sparkles,
} from 'lucide-react'
import { fmtNum, fmtUsd } from '@/lib/format'
import { cn } from '@/lib/utils'
import {
  buildCycleComparisonView,
  compactTokens,
  type CycleCardView,
} from './detail-cycle-model'

function barColorClass(pct: number | null): string {
  if (pct == null) return 'bg-muted-foreground/30'
  if (pct >= 95) return 'bg-[color:var(--status-bad)]'
  if (pct >= 80) return 'bg-[color:var(--status-warn)]'
  if (pct >= 65) return 'bg-[color:var(--status-caution)]'
  return 'bg-[color:var(--status-ok)]'
}

function textToneClass(pct: number | null): string {
  if (pct == null) return 'text-muted-foreground'
  if (pct >= 95) return 'text-[color:var(--status-bad)]'
  if (pct >= 80) return 'text-[color:var(--status-warn)]'
  if (pct >= 65) return 'text-[color:var(--status-caution)]'
  return 'text-foreground'
}

function DeltaChip({
  label,
  value,
  positiveIsHigher = true,
  direction,
}: {
  label: string
  value: string
  positiveIsHigher?: boolean
  direction: 'up' | 'down' | 'flat'
}) {
  const tone =
    direction === 'flat'
      ? 'border-border/70 bg-muted/40 text-muted-foreground'
      : (direction === 'up') === positiveIsHigher
        ? 'border-[color:var(--status-caution-border)] bg-[color:var(--status-caution-bg)] text-[color:var(--status-caution)]'
        : 'border-[color:var(--status-ok-border)] bg-[color:var(--status-ok-bg)] text-[color:var(--status-ok)]'
  return (
    <span
      className={cn(
        'inline-flex items-center gap-1 rounded-full border px-2 py-0.5 text-[11px] font-medium tabular-nums',
        tone
      )}
    >
      {direction === 'up' ? (
        <ArrowUpRight className='size-3 shrink-0' aria-hidden />
      ) : direction === 'down' ? (
        <ArrowDownRight className='size-3 shrink-0' aria-hidden />
      ) : (
        <Minus className='size-3 shrink-0' aria-hidden />
      )}
      <span className='opacity-80'>{label}</span>
      <span className='font-mono'>{value}</span>
    </span>
  )
}

function fmtSignedUsd(v: number): string {
  const abs = fmtUsd(Math.abs(v), 2)
  if (v > 0.005) return `+${abs}`
  if (v < -0.005) return `-${abs}`
  return '$0.00'
}

function fmtSignedPct(v: number): string {
  if (Math.abs(v) < 0.05) return '0.0%'
  return `${v > 0 ? '+' : ''}${v.toFixed(1)}%`
}

function CycleColumnBox({
  heading,
  badge,
  span,
  pct,
  cost,
  tokens,
  requests,
  estimatedTotalUsd,
  emptyNote,
  highlight = false,
  footer,
}: {
  heading: string
  badge?: string
  span: string
  pct: number | null
  cost: number
  tokens: number
  requests: number
  estimatedTotalUsd: number | null
  emptyNote?: string
  highlight?: boolean
  footer?: string | null
}) {
  return (
    <div
      className={cn(
        'flex min-w-0 flex-col rounded-lg border p-3',
        highlight
          ? 'border-primary/35 bg-primary/[0.04]'
          : 'border-border/70 bg-muted/20'
      )}
    >
      <div className='flex items-center justify-between gap-2'>
        <span className='text-xs font-semibold text-foreground'>{heading}</span>
        {badge ? (
          <span className='rounded-full border border-border/70 bg-background/70 px-1.5 py-0.5 text-[10px] font-medium text-muted-foreground'>
            {badge}
          </span>
        ) : null}
      </div>
      <div
        className='mt-0.5 truncate text-[11px] text-muted-foreground tabular-nums'
        title={span}
      >
        {span}
      </div>

      {emptyNote ? (
        <div className='my-auto py-4 text-xs text-muted-foreground'>
          {emptyNote}
        </div>
      ) : (
        <>
          <div className='mt-2.5 flex items-baseline justify-between gap-2'>
            <span
              className={cn(
                'font-mono text-lg leading-none font-bold tabular-nums',
                textToneClass(pct)
              )}
            >
              {pct == null ? '—' : `${pct.toFixed(0)}%`}
            </span>
            <span className='font-mono text-sm font-semibold text-foreground tabular-nums'>
              {fmtUsd(cost, 2)}
            </span>
          </div>
          <div className='mt-1.5 h-1.5 w-full overflow-hidden rounded-full bg-muted'>
            <div
              className={cn(
                'h-full rounded-full transition-all',
                barColorClass(pct)
              )}
              style={{ width: `${pct ?? 0}%` }}
            />
          </div>
          <div className='mt-2 flex flex-wrap items-center justify-between gap-x-2 gap-y-0.5 font-mono text-[11px] text-muted-foreground tabular-nums'>
            <span>{fmtNum(requests)} req</span>
            <span>{compactTokens(tokens)} tok</span>
          </div>
          <div className='mt-1.5 flex items-center justify-between gap-2 border-t border-border/50 pt-1.5 text-[11px] tabular-nums'>
            <span className='text-muted-foreground'>满额估算</span>
            <span className='font-mono font-medium text-foreground'>
              {estimatedTotalUsd == null
                ? '—'
                : `≈ ${fmtUsd(estimatedTotalUsd, 2)}`}
            </span>
          </div>
        </>
      )}
      {footer ? (
        <div className='mt-1.5 truncate text-[11px] text-muted-foreground tabular-nums'>
          {footer}
        </div>
      ) : null}
    </div>
  )
}

function CycleCard({ cycle }: { cycle: CycleCardView }) {
  const Icon = cycle.kind === '5h' ? Clock : CalendarClock
  const nextCycleFooter =
    cycle.kind === '7d'
      ? cycle.current.resetClock
        ? `下次重置周期：${cycle.current.resetClock}${cycle.current.resetCountdown ? ` · 剩 ${cycle.current.resetCountdown}` : ''}`
        : '下次重置周期：待探测'
      : cycle.current.resetClock
        ? `重置 ${cycle.current.resetClock}${cycle.current.resetCountdown ? ` · 剩 ${cycle.current.resetCountdown}` : ''}`
        : null

  return (
    <article
      data-cycle-card={cycle.kind}
      className='flex min-w-0 flex-col rounded-xl border border-border/80 bg-card p-3.5 sm:p-4'
    >
      <div className='flex flex-wrap items-start justify-between gap-2'>
        <div className='flex min-w-0 items-center gap-2'>
          <span
            className={cn(
              'grid size-7 shrink-0 place-items-center rounded-lg border',
              cycle.kind === '5h'
                ? 'border-sky-500/30 bg-sky-500/12 text-sky-600 dark:text-sky-400'
                : 'border-emerald-500/30 bg-emerald-500/12 text-emerald-600 dark:text-emerald-400'
            )}
          >
            <Icon className='size-3.5' aria-hidden />
          </span>
          <div className='min-w-0'>
            <h3 className='text-sm leading-tight font-semibold'>
              {cycle.title}
            </h3>
            <p className='text-[11px] text-muted-foreground'>
              {cycle.subtitle}
            </p>
          </div>
        </div>
        {cycle.current.resetCountdown ? (
          <span className='inline-flex items-center gap-1 rounded-full border border-border/70 bg-muted/40 px-2 py-0.5 font-mono text-[11px] font-medium text-muted-foreground tabular-nums'>
            {cycle.kind === '7d' ? '下次周期 ' : '距重置 '}
            {cycle.current.resetCountdown}
          </span>
        ) : null}
      </div>

      <div className='mt-3 grid grid-cols-1 gap-2.5 sm:grid-cols-2'>
        <CycleColumnBox
          heading={cycle.prevHeading}
          badge={
            cycle.previous.hasRecord
              ? cycle.previous.coverageComplete
                ? cycle.previous.sourceLabel
                : '部分覆盖'
              : undefined
          }
          span={cycle.previous.span}
          pct={cycle.previous.usedPct}
          cost={cycle.previous.cost}
          tokens={cycle.previous.tokens}
          requests={cycle.previous.requests}
          estimatedTotalUsd={cycle.previous.estimatedTotalUsd}
          emptyNote={
            cycle.previous.hasRecord
              ? undefined
              : '暂无上一周期统计 · 窗口翻转后自动归档统计结果'
          }
        />
        <CycleColumnBox
          heading={cycle.curHeading}
          badge={cycle.current.coverageComplete ? '进行中' : '部分统计'}
          span={cycle.current.span}
          pct={cycle.current.usedPct}
          cost={cycle.current.cost}
          tokens={cycle.current.tokens}
          requests={cycle.current.requests}
          estimatedTotalUsd={cycle.current.estimatedTotalUsd}
          highlight
          footer={nextCycleFooter}
        />
      </div>

      <div className='mt-3 rounded-lg border border-border/60 bg-muted/25 px-3 py-2.5'>
        <div className='flex flex-wrap items-center justify-between gap-2'>
          <div className='flex items-center gap-1.5 text-xs font-medium text-foreground'>
            <Sparkles
              className='size-3.5 text-[color:var(--status-ok)]'
              aria-hidden
            />
            <span>
              {cycle.kind === '5h'
                ? '本次 5 小时容量估算与剩余'
                : '本次 7 天容量估算与剩余'}
            </span>
          </div>
          <div className='flex items-baseline gap-2 font-mono tabular-nums'>
            <span className='text-sm font-bold text-foreground'>
              {cycle.projection.remaining == null
                ? '—'
                : `余 ${fmtUsd(cycle.projection.remaining, 2)}`}
            </span>
            {cycle.projection.total != null ? (
              <span className='text-[11px] text-muted-foreground'>
                / 总额 ≈ {fmtUsd(cycle.projection.total, 2)}
              </span>
            ) : null}
          </div>
        </div>
        <p className='mt-1 text-[11px] text-muted-foreground'>
          {cycle.projection.basis}
        </p>

        {cycle.delta ? (
          <div className='mt-2 flex flex-wrap items-center gap-1.5 border-t border-border/50 pt-2'>
            <span className='text-[11px] text-muted-foreground'>
              较上周期：
            </span>
            <DeltaChip
              label='花费'
              value={
                cycle.delta.costDiffPct != null
                  ? `${fmtSignedUsd(cycle.delta.costDiffUsd)} (${fmtSignedPct(cycle.delta.costDiffPct)})`
                  : fmtSignedUsd(cycle.delta.costDiffUsd)
              }
              direction={
                cycle.delta.costDiffUsd > 0.005
                  ? 'up'
                  : cycle.delta.costDiffUsd < -0.005
                    ? 'down'
                    : 'flat'
              }
            />
            {cycle.delta.ratioDiffPct != null ? (
              <DeltaChip
                label='已用'
                value={fmtSignedPct(cycle.delta.ratioDiffPct)}
                direction={
                  cycle.delta.ratioDiffPct > 0.5
                    ? 'up'
                    : cycle.delta.ratioDiffPct < -0.5
                      ? 'down'
                      : 'flat'
                }
              />
            ) : null}
            {cycle.delta.estimatedTotalDiffUsd != null ? (
              <DeltaChip
                label='满额估算'
                value={fmtSignedUsd(cycle.delta.estimatedTotalDiffUsd)}
                positiveIsHigher={false}
                direction={
                  cycle.delta.estimatedTotalDiffUsd > 0.01
                    ? 'up'
                    : cycle.delta.estimatedTotalDiffUsd < -0.01
                      ? 'down'
                      : 'flat'
                }
              />
            ) : null}
          </div>
        ) : null}
      </div>
    </article>
  )
}

/** `/vm/$id` 详情页主组件：单凭证 5H & 7D 周期统计对比。 */
export function VmCycleComparisonCard({
  vm,
  billing,
  now,
  className,
}: {
  vm: Vm
  billing?: VmDetailPayload['billing']
  now: number
  className?: string
}) {
  const view = buildCycleComparisonView(vm, billing, now)
  if (!view.applicable) return null

  return (
    <section
      aria-label='单凭证周期统计对比'
      className={cn(
        'rounded-xl border border-border/80 bg-card/80 p-3.5 sm:p-4',
        className
      )}
    >
      <div className='mb-3 flex flex-wrap items-center justify-between gap-2'>
        <div className='min-w-0'>
          <div className='flex flex-wrap items-center gap-2'>
            <h2 className='text-sm font-semibold'>单凭证周期统计对比</h2>
            <span className='inline-flex items-center gap-1 rounded-full border border-[color:var(--status-ok-border)] bg-[color:var(--status-ok-bg)] px-2 py-0.5 text-[11px] font-medium text-[color:var(--status-ok)]'>
              <Database className='size-3' aria-hidden />
              仅保留统计结果 · 独立于日志清理
            </span>
          </div>
          <p className='mt-0.5 text-xs text-muted-foreground'>
            {view.weeklyOnly
              ? '按当前绑定凭证隔离记录上个 7 天周期与本次 7 天（含下次重置）周期的汇总统计与容量估算。'
              : '按当前绑定凭证隔离记录 5 小时与 7 天上下周期统计、满额估算及剩余额度，不存储明细日志。'}
          </p>
        </div>
        {view.credentialTag ? (
          <span
            className='max-w-full truncate rounded-md border border-border/70 bg-muted/40 px-2 py-1 font-mono text-[11px] text-muted-foreground'
            title={`统计归属凭证：${view.credentialTag}`}
          >
            凭证 {view.credentialTag}
          </span>
        ) : null}
      </div>

      <div
        className={cn(
          'grid gap-3',
          view.cycles.length > 1 ? 'lg:grid-cols-2' : 'grid-cols-1'
        )}
      >
        {view.cycles.map((cycle) => (
          <CycleCard key={cycle.kind} cycle={cycle} />
        ))}
      </div>

      {view.cycles.some((c) => c.recentCycles.length > 1) ? (
        <details
          data-archived-cycles-strip
          className='group mt-3 rounded-lg border border-border/75 bg-muted/20'
        >
          <summary className='flex cursor-pointer list-none items-center justify-between gap-2 px-3 py-2 text-xs font-medium text-foreground select-none hover:bg-muted/35 [&::-webkit-details-marker]:hidden'>
            <span className='inline-flex items-center gap-1.5'>
              <History className='size-3.5 text-muted-foreground' aria-hidden />
              <span>历史周期统计摘要</span>
              <span className='rounded-full border border-border/70 bg-background/70 px-1.5 py-0.5 font-mono text-[10.5px] font-normal text-muted-foreground tabular-nums'>
                {view.cycles
                  .filter((c) => c.recentCycles.length > 0)
                  .map(
                    (c) => `${c.kind.toUpperCase()} ${c.recentCycles.length} 期`
                  )
                  .join(' · ')}
              </span>
            </span>
            <span className='inline-flex items-center gap-1.5 text-[11px] text-muted-foreground'>
              <span className='hidden sm:inline'>
                仅统计汇总 · 最多保留 12 期
              </span>
              <ChevronDown
                className='size-3.5 transition-transform group-open:rotate-180'
                aria-hidden
              />
            </span>
          </summary>

          <div
            className={cn(
              'grid gap-3 border-t border-border/65 p-3',
              view.cycles.filter((c) => c.recentCycles.length > 0).length > 1
                ? 'lg:grid-cols-2'
                : 'grid-cols-1'
            )}
          >
            {view.cycles
              .filter((c) => c.recentCycles.length > 0)
              .map((cycle) => (
                <div key={cycle.kind} className='min-w-0 space-y-1.5'>
                  <div className='flex items-center justify-between gap-2 text-[11px] font-semibold text-muted-foreground'>
                    <span>
                      {cycle.kind === '5h'
                        ? '5 小时已归档周期'
                        : '7 天已归档周期'}
                    </span>
                    <span className='font-normal tabular-nums'>
                      共 {cycle.recentCycles.length} 期
                    </span>
                  </div>
                  <div className='divide-y divide-border/50 overflow-hidden rounded-md border border-border/65 bg-background/60'>
                    {cycle.recentCycles.map((row) => (
                      <div
                        key={`${cycle.kind}:${row.start}:${row.end}`}
                        className='grid grid-cols-[minmax(0,1fr)_auto] items-center gap-x-3 gap-y-1 px-2.5 py-1.5 text-[11px] tabular-nums'
                      >
                        <div className='min-w-0'>
                          <div
                            className='truncate font-medium text-foreground'
                            title={row.span}
                          >
                            {row.span}
                          </div>
                          <div className='flex flex-wrap items-center gap-x-2 text-[10.5px] text-muted-foreground'>
                            <span className='font-mono'>
                              {fmtNum(row.requests)} req ·{' '}
                              {compactTokens(row.tokens)} tok
                            </span>
                            {!row.coverageComplete ? (
                              <span className='rounded bg-muted px-1 py-0 text-[10px]'>
                                部分覆盖
                              </span>
                            ) : null}
                          </div>
                        </div>
                        <div className='shrink-0 text-right font-mono'>
                          <div className='flex items-center justify-end gap-2'>
                            <span
                              className={cn(
                                'font-semibold',
                                textToneClass(row.usedPct)
                              )}
                            >
                              {row.usedPct == null
                                ? '—'
                                : `${row.usedPct.toFixed(0)}%`}
                            </span>
                            <span className='font-semibold text-foreground'>
                              {fmtUsd(row.cost, 2)}
                            </span>
                          </div>
                          <div className='text-[10.5px] text-muted-foreground'>
                            {row.estimatedTotalUsd == null
                              ? '满额 —'
                              : `满额 ≈${fmtUsd(row.estimatedTotalUsd, 2)}`}
                          </div>
                        </div>
                      </div>
                    ))}
                  </div>
                </div>
              ))}
          </div>
        </details>
      ) : null}
    </section>
  )
}

/** `VmDrawer` 抽屉内紧凑版：展示单凭证上下周期对比摘要与预计剩余。 */
export function VmCycleComparisonCompact({
  vm,
  billing,
  now,
  loading = false,
}: {
  vm: Vm
  billing?: VmDetailPayload['billing']
  now: number
  loading?: boolean
}) {
  const view = buildCycleComparisonView(vm, billing, now)
  if (!view.applicable) return null

  return (
    <div
      data-cycle-compact
      className='mt-3 rounded-lg border border-border/70 bg-muted/20 p-2.5'
    >
      <div className='mb-2 flex items-center justify-between gap-2'>
        <span className='text-[11px] font-semibold text-foreground'>
          单凭证周期对比
        </span>
        <span className='rounded-full border border-border/70 bg-background/70 px-1.5 py-0.5 text-[10px] text-muted-foreground'>
          仅统计摘要
        </span>
      </div>
      <div className='space-y-2'>
        {view.cycles.map((cycle) => (
          <div
            key={cycle.kind}
            className='rounded-md border border-border/60 bg-background/60 px-2.5 py-2 text-[11.5px]'
          >
            <div className='flex items-center justify-between gap-2'>
              <span className='font-semibold text-foreground'>
                {cycle.kind === '5h' ? '5H 周期' : '7D 周期'}
              </span>
              <span className='font-mono text-[11px] text-muted-foreground tabular-nums'>
                {cycle.projection.remaining != null
                  ? `预计余 ${fmtUsd(cycle.projection.remaining, 2)}`
                  : cycle.current.resetCountdown
                    ? `下次重置 ${cycle.current.resetCountdown}`
                    : '待估算'}
              </span>
            </div>
            <div className='mt-1.5 grid grid-cols-2 gap-2 font-mono text-[11px] tabular-nums'>
              <div className='min-w-0'>
                <div className='font-sans text-[10px] text-muted-foreground'>
                  上周期
                </div>
                {cycle.previous.hasRecord ? (
                  <div className='truncate text-foreground'>
                    {cycle.previous.usedPct != null
                      ? `${cycle.previous.usedPct.toFixed(0)}%`
                      : '—'}{' '}
                    · {fmtUsd(cycle.previous.cost, 2)}
                  </div>
                ) : (
                  <div className='font-sans text-[10.5px] text-muted-foreground'>
                    {loading && !billing ? '加载中…' : '暂无归档'}
                  </div>
                )}
              </div>
              <div className='min-w-0'>
                <div className='font-sans text-[10px] text-muted-foreground'>
                  本周期
                </div>
                <div className='truncate text-foreground'>
                  {cycle.current.usedPct != null
                    ? `${cycle.current.usedPct.toFixed(0)}%`
                    : '—'}{' '}
                  · {fmtUsd(cycle.current.cost, 2)}
                </div>
              </div>
            </div>
          </div>
        ))}
      </div>
    </div>
  )
}
