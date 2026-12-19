import type { Vm, VmDetailPayload } from '@/types/panel-vm'
import { ChartColumn, Layers } from 'lucide-react'
import {
  expiresAtToMs,
  fableCap,
  fableCardInfo,
  fmtResetClock,
  resetCountdown,
} from '@/lib/fable-status'
import { fmtNum, fmtUsd } from '@/lib/format'
import { cn } from '@/lib/utils'
import { isCodexVm } from '@/lib/vm-kind'
import { Button } from '@/components/ui/button'
import { quotaEvidence, ringToneForPct } from '@/features/vm/detail-events'
import {
  QuotaRing,
  SevenDayRequestsChart,
  type DailyRequestPoint,
} from '@/features/vm/detail-visuals'
import { describeCodexCredits } from '@/features/vm/openai-credits'
import { summaryWindows, type WindowReadout } from '@/features/vm/vm-rack-model'
import { summarizeUsageStats } from '@/features/vm/vm-stats-model'

function windowSubLabel(
  w: WindowReadout | undefined,
  hasToken: boolean,
  now: number,
  sampleClock: string | null,
  passive: boolean
): string {
  if (!hasToken) return '未绑定凭据'
  if (!w) return '未提供'
  if (w.note === '待刷新') {
    return sampleClock ? `已过期 · 采样于 ${sampleClock}` : '已过期 · 待刷新'
  }
  const reset = resetCountdown(w.reset, now)
  if (reset) return `${reset}后重置`
  const resetMs = expiresAtToMs(w.reset)
  if (resetMs > 0 && resetMs <= now) {
    return sampleClock ? `已过期 · 采样于 ${sampleClock}` : '已过期'
  }
  const prefix = passive ? '被动采样于' : '采样于'
  if (w.pct == null) return sampleClock ? `${prefix} ${sampleClock}` : '未探测'
  return sampleClock ? `${prefix} ${sampleClock}` : '已同步'
}

/**
 * 详情页关键指标双卡：左「官方额度」双环，右「近 7 天请求」折线 + 汇总。
 */
export function VmDetailMetrics({
  vm,
  detail,
  now,
  onOpenQuotaDetail,
  onOpenStats,
}: {
  vm: Vm
  detail?: VmDetailPayload | null
  now: number
  onOpenQuotaDetail: (trigger: HTMLElement) => void
  onOpenStats: (trigger: HTMLElement) => void
}) {
  const acc = (detail?.account as Record<string, unknown> | undefined) || {}
  const gpt = isCodexVm(vm)
  const hasToken = Boolean(vm.has_token)
  const ringWindows = summaryWindows(vm, now)
  const sample = quotaEvidence(vm, acc)
  const sampleClock = sample.sampledAt
    ? (fmtResetClock(new Date(sample.sampledAt).toISOString()) ?? null)
    : null

  const fable = !gpt ? fableCardInfo(vm, fableCap(undefined)) : null
  const creditView = gpt ? describeCodexCredits(vm, now) : null
  const anyStale =
    ringWindows.some((r) => r.window?.note === '待刷新') ||
    Boolean(
      vm.quota_observations?.official?.['5h']?.stale ||
      vm.quota_observations?.official?.['7d']?.stale
    )

  const usageStats = detail?.billing?.usage_stats
  const recent7 = usageStats?.history?.length
    ? summarizeUsageStats({ days: 7, history: usageStats.history }, now)
    : null
  const hasHistory =
    recent7 &&
    usageStats?.history.some((row) =>
      recent7.points.some((p) => p.day === row.day)
    )
  const points: DailyRequestPoint[] =
    hasHistory && Number.isFinite(recent7.summary.requests)
      ? recent7.points.map((p) => ({
          day: p.day,
          label: p.label.replace('-', '/'),
          requests: p.requests,
          errors: p.errors,
        }))
      : []

  const totalRequestsText =
    hasHistory && Number.isFinite(recent7.summary.requests)
      ? fmtNum(recent7.summary.requests)
      : '—'
  const successRate =
    hasHistory &&
    recent7.summary.requests > 0 &&
    Number.isFinite(recent7.summary.errors)
      ? `${Math.max(0, Math.min(100, ((recent7.summary.requests - recent7.summary.errors) / recent7.summary.requests) * 100)).toFixed(1)}%`
      : '—'
  const totalCostText =
    hasHistory && Number.isFinite(recent7.summary.cost)
      ? fmtUsd(recent7.summary.cost, 2)
      : '—'

  return (
    <div className='grid grid-cols-1 gap-4 lg:grid-cols-[minmax(0,1fr)_minmax(0,1.18fr)]'>
      <section className='min-w-0 rounded-xl border bg-card p-5'>
        <div className='mb-4 flex min-h-8 items-center justify-between gap-2'>
          <h2 className='text-[17px] font-semibold'>官方额度</h2>
          <Button
            type='button'
            variant='ghost'
            size='sm'
            className='h-8 gap-1.5 px-2 text-xs text-[color:var(--select-fg)] hover:bg-[color:var(--select-surface)] hover:text-[color:var(--select-fg)]'
            onClick={(e) => onOpenQuotaDetail(e.currentTarget)}
          >
            <ChartColumn className='size-3.5' aria-hidden='true' />
            查看明细
          </Button>
        </div>

        <div className='my-3 grid grid-cols-2 items-start text-center'>
          {ringWindows.map((item, idx) => (
            <QuotaRing
              key={item.key}
              label={item.label}
              pct={item.window?.pct ?? null}
              note={item.window?.note}
              tone={
                item.window?.pct != null
                  ? ringToneForPct(item.window.pct)
                  : item.window?.note === '待刷新'
                    ? 'caution'
                    : 'none'
              }
              subLabel={windowSubLabel(
                item.window,
                hasToken,
                now,
                sampleClock,
                sample.passive
              )}
              className={cn(
                'px-2',
                idx > 0 && 'border-l border-[color:var(--hairline)]'
              )}
            />
          ))}
        </div>

        <div className='mt-4 flex flex-wrap items-center justify-between gap-2 border-t border-[color:var(--hairline)] pt-3.5 text-[13px]'>
          <span className='inline-flex items-center gap-1.5 text-foreground'>
            <Layers
              className='size-4 text-muted-foreground'
              aria-hidden='true'
            />
            {gpt
              ? `Codex 积分 ${creditView?.balanceText ?? '—'}`
              : fable?.usedPct != null
                ? `Fable 周额度已用 ${Math.round(fable.usedPct)}%`
                : fable?.badgeText || 'Fable 未探测'}
          </span>
          <span className='text-xs text-muted-foreground tabular-nums'>
            {sampleClock
              ? `${anyStale ? '已过期 · 最近采样' : sample.passive ? '被动采样于' : '采样于'} ${sampleClock}`
              : '尚未采样'}
          </span>
        </div>
      </section>

      <section className='min-w-0 rounded-xl border bg-card p-5'>
        <div className='mb-4 flex min-h-8 items-center justify-between gap-2'>
          <h2 className='text-[17px] font-semibold'>近 7 天请求</h2>
          <Button
            type='button'
            variant='ghost'
            size='sm'
            className='h-8 gap-1.5 px-2 text-xs text-[color:var(--select-fg)] hover:bg-[color:var(--select-surface)] hover:text-[color:var(--select-fg)]'
            onClick={(e) => onOpenStats(e.currentTarget)}
          >
            <ChartColumn className='size-3.5' aria-hidden='true' />
            查看统计
          </Button>
        </div>

        <div className='grid grid-cols-3 gap-3'>
          <div className='min-w-0'>
            <span className='text-xs text-muted-foreground'>请求总数</span>
            <b className='mt-1 block truncate text-xl leading-tight font-semibold tracking-tight tabular-nums sm:text-[26px]'>
              {totalRequestsText}
            </b>
          </div>
          <div className='min-w-0'>
            <span className='text-xs text-muted-foreground'>成功率</span>
            <b className='mt-1 block truncate text-xl leading-tight font-semibold tracking-tight tabular-nums sm:text-2xl'>
              {successRate}
            </b>
          </div>
          <div className='min-w-0'>
            <span className='text-xs text-muted-foreground'>费用 · 官方价</span>
            <b className='mt-1 block truncate text-xl leading-tight font-semibold tracking-tight tabular-nums sm:text-2xl'>
              {totalCostText}
            </b>
          </div>
        </div>

        <SevenDayRequestsChart points={points} className='mt-4' />
      </section>
    </div>
  )
}
