import { useState } from 'react'
import { useMutation, useQueryClient } from '@tanstack/react-query'
import type { Vm, VmWindowProjection } from '@/types/panel-vm'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { fmtUsd } from '@/lib/format'
import { cn } from '@/lib/utils'
import { formatWindowSpend } from '@/lib/vm-usage'
import { Button } from '@/components/ui/button'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { dashboardQueryOptions } from '@/features/overview/queries'
import { Meter, ResetAt } from '@/features/vm/detail-section-primitives'
import {
  describeCodexCredits,
  formatOpenaiQuotaRefreshToast,
  type CodexCreditsStatusKey,
  type OpenaiQuotaPayload,
} from '@/features/vm/openai-credits'
import { vmQueryOptions, vmsListQueryOptions } from '@/features/vm/queries'
import { useVmPerms } from '@/features/vm/vm-perms'
import { vmWindows } from '@/features/vm/vm-rack-model'

function creditStatusTone(statusKey: CodexCreditsStatusKey): string {
  switch (statusKey) {
    case 'spendable':
      return 'text-[color:var(--status-ok)]'
    case 'stale':
      return 'text-[color:var(--status-warn)]'
    case 'rate_limited':
      return 'text-[color:var(--status-bad)]'
    default:
      return 'text-muted-foreground'
  }
}

export function OpenaiQuotaPanel({
  vm,
  now,
  cost5 = 0,
  cost7 = 0,
  proj5,
  proj7,
}: {
  vm: Vm
  now: number
  cost5?: number
  cost7?: number
  proj5?: VmWindowProjection | null
  proj7?: VmWindowProjection | null
}) {
  const qc = useQueryClient()
  const [confirm, setConfirm] = useState(false)
  const canUse = useVmPerms().credential
  const resetCredits = vm.reset_credits
  const available = Math.max(0, Number(resetCredits?.available_count) || 0)
  const expiry = resetCredits?.credits?.[0]?.expires_at
  const creditView = describeCodexCredits(vm, now)

  const refreshAll = async () => {
    await Promise.all([
      qc.invalidateQueries({ queryKey: vmQueryOptions(vm.id).queryKey }),
      qc.invalidateQueries({ queryKey: vmsListQueryOptions().queryKey }),
      qc.invalidateQueries({ queryKey: dashboardQueryOptions().queryKey }),
    ])
  }

  const queryQuota = useMutation({
    mutationFn: () =>
      api<OpenaiQuotaPayload>(
        `/api/panel/vms/${encodeURIComponent(vm.id)}/openai-quota/refresh`,
        { method: 'POST' }
      ),
    onSuccess: async (data) => {
      await refreshAll()
      toast.success(formatOpenaiQuotaRefreshToast(data))
    },
    onError: (error: Error) => toast.error(error.message),
  })

  const resetQuota = useMutation({
    meta: { vmWrite: true },
    mutationFn: () =>
      api<OpenaiQuotaPayload>(
        `/api/panel/vms/${encodeURIComponent(vm.id)}/openai-quota/reset`,
        { method: 'POST', signal: AbortSignal.timeout(90_000) }
      ),
    onSuccess: async (data) => {
      setConfirm(false)
      await refreshAll()
      if (data?.warning === 'reset_credit_cache_refresh_failed') {
        toast.warning('重置券已消费，但回读额度失败，请再点刷新')
        return
      }
      toast.success('已使用一张重置券')
    },
    onError: (error: Error) => toast.error(error.message),
  })

  const busy = queryQuota.isPending || resetQuota.isPending
  return (
    <div className='grid gap-3'>
      <p className='m-0 text-xs text-muted-foreground'>Codex 额度</p>
      {vmWindows(vm, now).map((w) => {
        const proj = w.key === '5h' ? proj5 : w.key === '7d' ? proj7 : undefined
        const cost = w.key === '5h' ? cost5 : w.key === '7d' ? cost7 : 0
        const hint =
          w.pct == null
            ? unprobedQuotaHint(w.note ?? '未探测', cost, proj)
            : w.key === '5h'
              ? quotaHint(vm.status_5h, cost5, vm.estimate_5h, proj5)
              : w.key === '7d'
                ? quotaHint(vm.status_7d, cost7, vm.estimate_7d, proj7)
                : undefined
        return (
          <div key={w.key} className='grid gap-1.5'>
            <Meter
              label={codexWindowMeterLabel(w.key, w.windowMinutes)}
              value={w.pct}
              hint={hint}
            />
            <div className='text-[11px] text-muted-foreground'>
              {w.key} 重置 <ResetAt value={w.reset} now={now} />
            </div>
          </div>
        )
      })}

      <div className='grid gap-1.5 rounded-md border bg-muted/20 px-3 py-2 text-xs'>
        <div className='flex flex-wrap items-baseline justify-between gap-2'>
          <span className='text-muted-foreground'>Codex 积分余额</span>
          <span className='font-mono font-semibold tabular-nums'>
            {creditView.balanceText}
          </span>
        </div>
        <div className='flex flex-wrap items-baseline justify-between gap-2 text-[11px]'>
          <span className='text-muted-foreground'>积分状态</span>
          <span
            className={cn(
              'font-medium',
              creditStatusTone(creditView.statusKey)
            )}
            title={
              creditView.fetchedAtMs != null
                ? `查询时间 ${new Date(creditView.fetchedAtMs).toLocaleString()}`
                : undefined
            }
          >
            {creditView.statusText}
            {creditView.statusKey === 'stale' ? '（上次查询余额，待刷新）' : ''}
            {creditView.fetchedAtMs != null ? (
              <span className='ml-1.5 font-normal text-muted-foreground tabular-nums'>
                · {new Date(creditView.fetchedAtMs).toLocaleString()}
                {creditView.agoText ? `（${creditView.agoText}）` : ''}
              </span>
            ) : null}
          </span>
        </div>
        <div className='flex flex-wrap items-baseline justify-between gap-2 border-t pt-1.5 text-[11px]'>
          <span className='text-muted-foreground'>重置券</span>
          <span className='font-mono tabular-nums'>
            {resetCredits ? `${available} 张` : '未查询'}
          </span>
        </div>
        {expiry ? (
          <p className='m-0 text-[11px] text-muted-foreground'>
            最近一张到期 <ResetAt value={expiry} now={now} />
          </p>
        ) : null}
      </div>

      {canUse ? (
        <div className='flex flex-wrap items-center gap-2'>
          <Button
            size='sm'
            variant='outline'
            disabled={busy}
            onClick={() => queryQuota.mutate()}
          >
            {queryQuota.isPending ? '刷新中…' : '刷新额度和积分'}
          </Button>
          <Button
            size='sm'
            variant='destructive'
            disabled={busy || available < 1}
            onClick={() => setConfirm(true)}
          >
            {resetQuota.isPending ? '使用中…' : '使用重置券'}
          </Button>
        </div>
      ) : null}
      <ConfirmDialog
        open={confirm}
        onOpenChange={setConfirm}
        title='使用一张重置券'
        desc={`将消费 1 / ${available} 张上游重置券，不可退回。`}
        confirmText='确认使用'
        destructive
        isLoading={resetQuota.isPending}
        handleConfirm={() => resetQuota.mutate()}
      />
    </div>
  )
}

function codexWindowMeterLabel(
  id: string,
  windowMinutes?: number | null
): string {
  const m = id.match(/^(\d+)([mhd])$/)
  if (m) {
    const unit = m[2] === 'd' ? '天' : m[2] === 'h' ? '小时' : '分钟'
    return `${m[1]} ${unit}已用`
  }
  if (windowMinutes != null && windowMinutes > 0) {
    if (windowMinutes > 1440 && windowMinutes % 1440 === 0) {
      return `${windowMinutes / 1440} 天已用`
    }
    if (windowMinutes % 60 === 0) {
      return `${windowMinutes / 60} 小时已用`
    }
    return `${windowMinutes} 分钟已用`
  }
  return `${id} 已用`
}

function unprobedQuotaHint(
  base: string,
  cost: number,
  proj?: VmWindowProjection | null
): string {
  if (
    proj?.source === 'previous' &&
    proj.total_usd != null &&
    proj.remaining_usd != null
  ) {
    return [
      base,
      `${fmtUsd(cost, 2)} / ≈${fmtUsd(proj.total_usd, 2)}`,
      `余 ${fmtUsd(proj.remaining_usd, 2)}（按上个窗口）`,
    ].join(' · ')
  }
  return base
}

function quotaHint(
  status: unknown,
  cost: number,
  est: Vm['estimate_5h'],
  proj?: VmWindowProjection | null
): string {
  const bits: string[] = []
  const text = String(status || '').trim()
  if (text) bits.push(text)
  const spend =
    proj?.source === 'previous' &&
    proj.total_usd != null &&
    proj.remaining_usd != null
      ? {
          costText: `${fmtUsd(cost, 2)} / ≈${fmtUsd(proj.total_usd, 2)}`,
          remainText: `余 ${fmtUsd(proj.remaining_usd, 2)}（按上个窗口）`,
        }
      : formatWindowSpend(cost, est)
  if (spend.costText) bits.push(spend.costText)
  if (spend.remainText) bits.push(spend.remainText)
  if (!spend.costText) bits.push(`合计 ${fmtUsd(cost, 2)}`)
  return bits.join(' · ')
}
