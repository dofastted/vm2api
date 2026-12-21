import type { Vm, VmDetailPayload } from '@/types/panel-vm'
import { ChartColumn, Layers } from 'lucide-react'
import {
  expiresAtToMs,
  fableCap,
  fableCardInfo,
  resetCountdown,
} from '@/lib/fable-status'
import { cn } from '@/lib/utils'
import { isCodexVm } from '@/lib/vm-kind'
import { Button } from '@/components/ui/button'
import {
  fmtClock,
  quotaEvidence,
  ringToneForPct,
  windowSample,
} from '@/features/vm/detail-events'
import { QuotaRing, SevenDayRequestsCard } from '@/features/vm/detail-visuals'
import { describeCodexCredits } from '@/features/vm/openai-credits'
import { summaryWindows, type WindowReadout } from '@/features/vm/vm-rack-model'

function windowSubLabel(
  w: WindowReadout | undefined,
  vm: Vm,
  now: number
): string {
  if (!vm.has_token) return '未绑定凭据'
  if (!w) return '未提供'
  const sample = windowSample(vm, w.key)
  const sampleClock = sample?.clock
  if (w.note === '待刷新' || sample?.stale) {
    return sampleClock ? `已过期 · 采样于 ${sampleClock}` : '已过期 · 待刷新'
  }
  const reset = resetCountdown(w.reset, now)
  if (reset) return `${reset}后重置`
  const resetMs = expiresAtToMs(w.reset)
  if (resetMs > 0 && resetMs <= now) {
    return sampleClock ? `已过期 · 采样于 ${sampleClock}` : '已过期'
  }
  const prefix = sample?.passive ? '被动采样于' : '采样于'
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
  const ringWindows = summaryWindows(vm, now)
  const sample = quotaEvidence(vm, acc)
  const sampleClock = sample.sampledAt ? fmtClock(sample.sampledAt) : null

  const fable = !gpt ? fableCardInfo(vm, fableCap(undefined)) : null
  const creditView = gpt ? describeCodexCredits(vm, now) : null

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

        <div
          className={cn(
            'my-3 grid items-start text-center',
            ringWindows.length === 1 ? 'grid-cols-1' : 'grid-cols-2'
          )}
        >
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
              subLabel={windowSubLabel(item.window, vm, now)}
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
              ? `${sample.passive ? '被动采样于' : '采样于'} ${sampleClock}`
              : '尚未采样'}
          </span>
        </div>
      </section>

      <SevenDayRequestsCard
        detail={detail}
        now={now}
        onOpenStats={onOpenStats}
      />
    </div>
  )
}
