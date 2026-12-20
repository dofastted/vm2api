import { useRef } from 'react'
import { useMutation, useQueryClient } from '@tanstack/react-query'
import type { AutoStopSummary } from '@/types/panel-vm'
import { Clock, PowerOff, X } from 'lucide-react'
import { toast } from 'sonner'
import { cancelGeminiAutoStop, cancelVmAutoStop } from '@/lib/api'
import { fmtExpiresAt } from '@/lib/format'
import { cn } from '@/lib/utils'
import { useNow } from '@/hooks/use-now'
import { Button } from '@/components/ui/button'
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from '@/components/ui/tooltip'
import {
  GEMINI_INVENTORY_KEY,
  type BeginGeminiWrite,
} from '@/features/import/gemini-operations'
import { lifecycleEndReasonLabel } from '@/features/lifecycles/labels'
import { dashboardQueryOptions } from '@/features/overview/queries'
import { vmQueryOptions, vmsListQueryOptions } from '@/features/vm/queries'

export function resolveAutoStopRemainingSec(
  autoStop: AutoStopSummary,
  nowMs: number = Date.now()
): number | null {
  if (autoStop.state !== 'pending') return null
  const dueMs = Date.parse(autoStop.due_at || '')
  if (Number.isFinite(dueMs)) {
    return Math.max(0, Math.ceil((dueMs - nowMs) / 1000))
  }
  if (
    typeof autoStop.remaining_sec === 'number' &&
    Number.isFinite(autoStop.remaining_sec)
  ) {
    return Math.max(0, Math.ceil(autoStop.remaining_sec))
  }
  return null
}

export function formatAutoStopCountdown(
  autoStop: AutoStopSummary,
  nowMs: number = Date.now(),
  isGemini = false
): string {
  const verb = isGemini ? '自动停用' : '自动关机'
  const sec = resolveAutoStopRemainingSec(autoStop, nowMs)
  if (sec == null) return `待${verb}`
  if (sec <= 0) return `即将${verb}`
  if (sec < 60) return `不足 1 分钟后${verb}`
  const totalMin = Math.ceil(sec / 60)
  if (totalMin < 60) return `${totalMin} 分钟后${verb}`
  const hours = Math.floor(totalMin / 60)
  const mins = totalMin % 60
  return mins > 0
    ? `${hours} 小时 ${mins} 分钟后${verb}`
    : `${hours} 小时后${verb}`
}

export function autoStopTooltip(
  autoStop: AutoStopSummary,
  isGemini = false
): string {
  const action = isGemini ? '停用' : '关机'
  const lines: string[] = []
  const reasonLabel = lifecycleEndReasonLabel(autoStop.reason)
  if (autoStop.state === 'pending') {
    lines.push(`触发原因：${reasonLabel}`)
    if (autoStop.detected_at) {
      lines.push(`检测时间：${fmtExpiresAt(autoStop.detected_at)}`)
    }
    if (autoStop.due_at) {
      lines.push(`计划${action}：${fmtExpiresAt(autoStop.due_at)}`)
    }
    if (autoStop.last_error) {
      lines.push(`最近重试错误：${autoStop.last_error}`)
    }
  } else if (autoStop.state === 'completed') {
    lines.push(`已因「${reasonLabel}」自动${action}`)
    if (autoStop.stopped_at) {
      lines.push(`${action}时间：${fmtExpiresAt(autoStop.stopped_at)}`)
    }
  }
  return lines.join('\n')
}

export function AutoStopBadge({
  vmId,
  beginWrite,
  isGemini = false,
  autoStop,
  canCancel = false,
  compact = false,
  className,
}: {
  vmId: string
  beginWrite?: BeginGeminiWrite
  isGemini?: boolean
  autoStop?: AutoStopSummary | null
  canCancel?: boolean
  compact?: boolean
  className?: string
}) {
  const qc = useQueryClient()
  const now = useNow(30_000, autoStop?.state === 'pending')
  const verb = isGemini ? '自动停用' : '自动关机'
  const submitting = useRef(false)
  const mutation = useMutation({
    onMutate: () => beginWrite?.('取消自动停用'),
    mutationFn: () =>
      isGemini ? cancelGeminiAutoStop(vmId) : cancelVmAutoStop(vmId),
    onSuccess: async (data) => {
      if (!beginWrite)
        toast.success(
          data.cancelled ? `已取消${verb}` : `${verb}计划已变更，已同步最新状态`
        )
      await Promise.all([
        ...(isGemini
          ? [qc.invalidateQueries({ queryKey: GEMINI_INVENTORY_KEY })]
          : [
              qc.invalidateQueries({
                queryKey: vmsListQueryOptions().queryKey,
              }),
              qc.invalidateQueries({ queryKey: vmQueryOptions(vmId).queryKey }),
            ]),
        qc.invalidateQueries({ queryKey: dashboardQueryOptions().queryKey }),
        qc.invalidateQueries({ queryKey: ['panel', 'credential-lifecycles'] }),
      ])
    },
    onError: (error: Error) => {
      if (!beginWrite) toast.error(error.message)
    },
    onSettled: (data, error, _, finish) => {
      submitting.current = false
      // 取消成功会移除徽标，详情始终通过同一条全局通知反馈结果。
      finish?.(error ? 'error' : data?.cancelled ? 'success' : 'changed', true)
    },
  })
  const cancel = () => {
    if (submitting.current || mutation.isPending) return
    submitting.current = true
    mutation.mutate()
  }

  if (!autoStop || autoStop.state === 'cancelled') return null
  if (autoStop.state !== 'pending' && autoStop.state !== 'completed') {
    return null
  }

  const tip = autoStopTooltip(autoStop, isGemini)
  const reasonLabel = lifecycleEndReasonLabel(autoStop.reason)

  if (autoStop.state === 'completed') {
    return (
      <Tooltip>
        <TooltipTrigger asChild>
          <span
            data-auto-stop-state='completed'
            className={cn(
              'inline-flex shrink-0 items-center gap-1 rounded-[5px] border border-[color:var(--status-bad)]/30 bg-[color:var(--status-bad-bg)] font-medium text-[color:var(--status-bad)]',
              compact
                ? 'px-1.5 py-0.5 text-[10.5px] leading-none'
                : 'px-2.5 py-1 text-xs',
              className
            )}
            onClick={(e) => e.stopPropagation()}
            onKeyDown={(e) => e.stopPropagation()}
          >
            <PowerOff className={compact ? 'size-3' : 'size-3.5'} aria-hidden />
            <span>已{verb}</span>
            {!compact && autoStop.stopped_at ? (
              <span className='font-mono text-[11px] tabular-nums opacity-85'>
                · {fmtExpiresAt(autoStop.stopped_at)}（{reasonLabel}）
              </span>
            ) : null}
          </span>
        </TooltipTrigger>
        <TooltipContent className='whitespace-pre-line'>{tip}</TooltipContent>
      </Tooltip>
    )
  }

  const countdown = formatAutoStopCountdown(autoStop, now, isGemini)

  if (compact) {
    return (
      <span
        data-auto-stop-state='pending'
        className={cn(
          'inline-flex shrink-0 items-center gap-1 rounded-[5px] border border-[color:var(--status-warn)]/40 bg-[color:var(--status-warn-bg)] px-1.5 py-0.5 text-[10.5px] leading-none font-medium text-[color:var(--status-warn)] tabular-nums',
          className
        )}
        onClick={(e) => e.stopPropagation()}
        onKeyDown={(e) => e.stopPropagation()}
      >
        <Tooltip>
          <TooltipTrigger asChild>
            <span className='inline-flex items-center gap-1'>
              <Clock className='size-3 shrink-0' aria-hidden />
              <span>{countdown}</span>
            </span>
          </TooltipTrigger>
          <TooltipContent className='whitespace-pre-line'>{tip}</TooltipContent>
        </Tooltip>
        {canCancel ? (
          <button
            type='button'
            disabled={mutation.isPending}
            onClick={(e) => {
              e.stopPropagation()
              cancel()
            }}
            aria-label={`取消${verb}`}
            title={`取消${verb}`}
            className='ml-0.5 inline-flex min-h-6 items-center gap-0.5 rounded px-1 py-0.5 text-[10px] font-semibold underline-offset-2 transition-colors hover:bg-black/10 hover:underline focus-visible:ring-1 focus-visible:ring-current focus-visible:outline-none disabled:opacity-50 dark:hover:bg-white/15 pointer-coarse:min-h-11 pointer-coarse:px-2'
          >
            <X className='size-2.5' aria-hidden />
            <span>{mutation.isPending ? '取消中…' : `取消${verb}`}</span>
          </button>
        ) : null}
      </span>
    )
  }

  return (
    <div
      data-auto-stop-state='pending'
      role='status'
      className={cn(
        'flex flex-wrap items-center justify-between gap-2 rounded-lg border border-[color:var(--status-warn)]/40 bg-[color:var(--status-warn-bg)] px-3 py-2 text-xs text-[color:var(--status-warn)]',
        className
      )}
      onClick={(e) => e.stopPropagation()}
      onKeyDown={(e) => e.stopPropagation()}
    >
      <div className='flex min-w-0 flex-wrap items-center gap-x-2 gap-y-0.5'>
        <Clock className='size-3.5 shrink-0' aria-hidden />
        <span className='font-semibold tabular-nums'>{countdown}</span>
        <span className='opacity-90'>· 原因：{reasonLabel}</span>
        {autoStop.due_at ? (
          <span className='font-mono text-[11px] tabular-nums opacity-80'>
            （预计 {fmtExpiresAt(autoStop.due_at)}）
          </span>
        ) : null}
        {autoStop.last_error ? (
          <span className='text-[11px] opacity-80'>
            · 上次重试失败：{autoStop.last_error}
          </span>
        ) : null}
      </div>
      {canCancel ? (
        <Button
          type='button'
          size='sm'
          variant='outline'
          disabled={mutation.isPending}
          onClick={cancel}
          className='h-7 border-current/40 bg-background/80 px-2.5 text-xs text-current hover:bg-background'
        >
          {mutation.isPending ? '取消中…' : `取消${verb}`}
        </Button>
      ) : null}
    </div>
  )
}
