import { Loader2 } from 'lucide-react'
import { cn } from '@/lib/utils'
import { Badge } from '@/components/ui/badge'
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from '@/components/ui/tooltip'
import type { LiveLogsStatus, LivePauseReason } from './live-stream'

export type LiveStatusBadgeProps = {
  status: LiveLogsStatus
  bursting?: boolean
  pendingCount?: number
  pauseReason?: LivePauseReason | null
  /** 降级轮询时的真实轮询间隔（毫秒），默认 5000。 */
  pollIntervalMs?: number
  isMobile?: boolean
  onTogglePause?: () => void
}

function formatPollIntervalSeconds(pollIntervalMs: number): string {
  const seconds = pollIntervalMs / 1000
  return Number.isInteger(seconds) ? String(seconds) : seconds.toFixed(1)
}

function formatStatusLabel(
  status: LiveLogsStatus,
  bursting: boolean,
  pendingCount: number,
  pollIntervalMs: number
): string {
  if (status === 'live') {
    return bursting ? '实时 · 高频' : '实时'
  }
  if (status === 'reconnecting') {
    return '重连中…'
  }
  if (status === 'paused') {
    return pendingCount > 0 ? `已暂停 · ${pendingCount} 条待插入` : '已暂停'
  }
  return `轮询中 · 每 ${formatPollIntervalSeconds(pollIntervalMs)} 秒`
}

function formatStatusTooltip(
  status: LiveLogsStatus,
  bursting: boolean,
  pollIntervalMs: number,
  pauseReason?: LivePauseReason | null
): string {
  if (status === 'live') {
    return bursting
      ? '每秒新增过多，已暂停逐行插入，点击提示合并'
      : '点击暂停实时插入'
  }
  if (status === 'reconnecting') {
    return '实时日志流重连中'
  }
  if (status === 'paused') {
    switch (pauseReason) {
      case 'manual':
        return '已手动暂停，点击恢复实时插入'
      case 'multi-page':
        return '已加载多页历史，点击回到顶部并恢复实时插入'
      case 'scrolled':
        return '已向下滚动浏览，点击回到顶部并恢复实时插入'
      case 'detail':
        return '正在查看日志详情，关闭后自动恢复'
      case 'selection':
        return '已选中日志文本，取消选中或点击恢复实时插入'
      case 'focus':
        return '键盘聚焦在日志表中，移出焦点或点击恢复实时插入'
      default:
        return '点击恢复实时插入'
    }
  }
  return `实时流不可用，已自动回退为每 ${formatPollIntervalSeconds(pollIntervalMs)} 秒轮询`
}

export function LiveStatusBadge({
  status,
  bursting = false,
  pendingCount = 0,
  pauseReason = null,
  pollIntervalMs = 5000,
  isMobile = false,
  onTogglePause,
}: LiveStatusBadgeProps) {
  const interactive = status === 'live' || status === 'paused'
  const label = formatStatusLabel(
    status,
    bursting,
    pendingCount,
    pollIntervalMs
  )
  const tooltip = formatStatusTooltip(
    status,
    bursting,
    pollIntervalMs,
    pauseReason
  )

  const handleClick = () => {
    if (!interactive) return
    onTogglePause?.()
  }

  return (
    <Tooltip>
      <TooltipTrigger asChild>
        <Badge
          asChild
          variant='outline'
          className={cn(
            'h-6 gap-1.5 px-2 text-[11px] font-medium transition-colors select-none',
            interactive
              ? 'cursor-pointer hover:border-foreground/40 hover:bg-accent/40'
              : 'cursor-default opacity-85',
            status === 'live' && 'border-border/70 text-foreground',
            status === 'paused' &&
              'border-[color:var(--status-caution)]/45 text-[color:var(--status-caution)]',
            (status === 'reconnecting' || status === 'polling') &&
              'border-border/60 text-muted-foreground'
          )}
        >
          <button
            type='button'
            onClick={handleClick}
            aria-disabled={!interactive ? 'true' : undefined}
            aria-label={label}
            data-live-status={status}
            data-live-bursting={bursting ? 'true' : undefined}
            data-pause-reason={
              status === 'paused' && pauseReason ? pauseReason : undefined
            }
          >
            {status === 'live' ? (
              <span className='relative flex h-1.5 w-1.5 shrink-0'>
                <span className='absolute inline-flex h-full w-full animate-ping rounded-full bg-[color:var(--status-ok)] opacity-75 motion-reduce:animate-none' />
                <span className='relative inline-flex h-1.5 w-1.5 rounded-full bg-[color:var(--status-ok)]' />
              </span>
            ) : status === 'reconnecting' ? (
              <Loader2
                aria-hidden='true'
                className='h-3 w-3 shrink-0 animate-spin text-muted-foreground motion-reduce:animate-none'
              />
            ) : status === 'paused' ? (
              <span
                aria-hidden='true'
                className='inline-flex h-1.5 w-1.5 shrink-0 rounded-full bg-[color:var(--status-caution)]'
              />
            ) : (
              <span
                aria-hidden='true'
                className='inline-flex h-1.5 w-1.5 shrink-0 rounded-full bg-muted-foreground/70'
              />
            )}
            {isMobile ? (
              <>
                <span className='sr-only'>{label}</span>
                {pendingCount > 0 ? (
                  <span className='font-mono tabular-nums'>
                    {pendingCount > 99 ? '99+' : pendingCount}
                  </span>
                ) : null}
              </>
            ) : (
              <span>{label}</span>
            )}
          </button>
        </Badge>
      </TooltipTrigger>
      <TooltipContent>{tooltip}</TooltipContent>
    </Tooltip>
  )
}
