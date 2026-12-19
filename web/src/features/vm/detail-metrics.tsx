import type { Vm, VmDetailPayload } from '@/types/panel-vm'
import { BarChart3, Gauge, Layers } from 'lucide-react'
import {
  expiresAtToMs,
  fableCap,
  fableCardInfo,
  fmtResetClock,
  resetCountdown,
} from '@/lib/fable-status'
import { fmtNum, fmtUsd } from '@/lib/format'
import { isCodexVm } from '@/lib/vm-kind'
import { vmWeekOutcome } from '@/lib/vm-usage'
import { Button } from '@/components/ui/button'
import { ringToneForPct } from '@/features/vm/detail-events'
import {
  QuotaRing,
  SevenDayRequestsChart,
  type DailyRequestPoint,
} from '@/features/vm/detail-visuals'
import { describeCodexCredits } from '@/features/vm/openai-credits'
import { vmWindows, type WindowReadout } from '@/features/vm/vm-rack-model'
import { summarizeUsageStats } from '@/features/vm/vm-stats-model'

function latestSampleClock(
  vm: Vm,
  acc: Record<string, unknown>
): string | null {
  const raw =
    (acc.last_probe_check as { at?: string } | undefined)?.at ??
    vm.last_probe_check?.at ??
    (acc.last_probe as { at?: string } | undefined)?.at ??
    vm.last_probe?.at ??
    vm.quota_observations?.official?.updated_at ??
    vm.codex_credits?.fetched_at ??
    vm.reset_credits?.fetched_at
  if (raw == null || raw === '') return null
  return fmtResetClock(raw) ?? null
}

function windowSubLabel(
  w: WindowReadout | undefined,
  hasToken: boolean,
  now: number,
  sampleClock: string | null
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
  if (w.pct == null) return sampleClock ? `采样于 ${sampleClock}` : '未探测'
  return sampleClock ? `采样于 ${sampleClock}` : '已同步'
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
  onOpenQuotaDetail: () => void
  onOpenStats: () => void
}) {
  const acc = (detail?.account as Record<string, unknown> | undefined) || {}
  const gpt = isCodexVm(vm)
  const hasToken = Boolean(vm.has_token)
  const windows = vmWindows(vm, now)
  const w5 = windows.find((w) => w.key === '5h') ?? windows[0]
  const w7 = windows.find((w) => w.key === '7d') ?? windows[1]
  const sampleClock = latestSampleClock(vm, acc)

  const fable = !gpt ? fableCardInfo(vm, fableCap(undefined)) : null
  const creditView = gpt ? describeCodexCredits(vm, now) : null
  const anyStale =
    w5?.note === '待刷新' ||
    w7?.note === '待刷新' ||
    Boolean(
      vm.quota_observations?.official?.['5h']?.stale ||
      vm.quota_observations?.official?.['7d']?.stale
    )

  const usageStats = detail?.billing?.usage_stats
  const recent7 = usageStats?.history
    ? summarizeUsageStats({ days: 7, history: usageStats.history }, now)
    : null
  const points: DailyRequestPoint[] = recent7
    ? recent7.points.map((p) => ({
        day: p.day,
        label: p.label.replace('-', '/'),
        requests: p.requests,
        errors: p.errors,
      }))
    : []

  const weekFallback = vmWeekOutcome(vm)
  const totalRequests = recent7 ? recent7.summary.requests : weekFallback.req
  const totalErrors = recent7
    ? recent7.summary.errors
    : weekFallback.known
      ? weekFallback.fail
      : null
  const successRate =
    totalRequests > 0 && totalErrors != null && Number.isFinite(totalErrors)
      ? `${Math.max(0, Math.min(100, ((totalRequests - totalErrors) / totalRequests) * 100)).toFixed(1)}%`
      : '—'
  const totalCost = recent7 ? recent7.summary.cost : weekFallback.cost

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
            onClick={onOpenQuotaDetail}
          >
            <Gauge className='size-3.5' aria-hidden='true' />
            查看明细
          </Button>
        </div>

        <div className='my-3 grid grid-cols-2 items-start text-center'>
          <QuotaRing
            label={w5?.key === '5h' || !w5 ? '5 小时已用' : `${w5.label} 已用`}
            pct={w5?.pct ?? null}
            note={w5?.note}
            tone={
              w5?.pct != null
                ? ringToneForPct(w5.pct)
                : w5?.note === '待刷新'
                  ? 'caution'
                  : 'none'
            }
            subLabel={windowSubLabel(w5, hasToken, now, sampleClock)}
            className='px-2'
          />
          <QuotaRing
            label={w7?.key === '7d' || !w7 ? '7 天已用' : `${w7.label} 已用`}
            pct={w7?.pct ?? null}
            note={w7?.note}
            tone={
              w7?.pct != null
                ? ringToneForPct(w7.pct)
                : w7?.note === '待刷新'
                  ? 'caution'
                  : 'none'
            }
            subLabel={windowSubLabel(w7, hasToken, now, sampleClock)}
            className='border-l border-[color:var(--hairline)] px-2'
          />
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
              ? `${anyStale ? '已过期 · 最近采样' : '采样于'} ${sampleClock}`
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
            onClick={onOpenStats}
          >
            <BarChart3 className='size-3.5' aria-hidden='true' />
            查看统计
          </Button>
        </div>

        <div className='grid grid-cols-3 gap-3'>
          <div className='min-w-0'>
            <span className='text-xs text-muted-foreground'>请求总数</span>
            <b className='mt-1 block truncate text-xl leading-tight font-semibold tracking-tight tabular-nums sm:text-[26px]'>
              {fmtNum(totalRequests)}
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
              {fmtUsd(totalCost, 2)}
            </b>
          </div>
        </div>

        <SevenDayRequestsChart points={points} className='mt-4' />
      </section>
    </div>
  )
}
