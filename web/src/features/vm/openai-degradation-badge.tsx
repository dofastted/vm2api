import type { Vm } from '@/types/panel-vm'
import { cn } from '@/lib/utils'
import { isCodexVm } from '@/lib/vm-kind'
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from '@/components/ui/tooltip'
import { degradationTooltip } from './openai-degradation-tooltip'

export function OpenAiDegradationBadge({
  vm,
  compact = false,
  showUnknown = false,
  className,
}: {
  vm: Vm
  compact?: boolean
  showUnknown?: boolean
  className?: string
}) {
  if (!isCodexVm(vm)) return null
  const deg = vm.openai_degradation
  const status = deg?.status

  if (status !== 'degraded' && status !== 'normal') {
    if (deg?.restricted) {
      const tip = degradationTooltip(deg)
      return (
        <Tooltip>
          <TooltipTrigger asChild>
            <span
              data-openai-degradation='restricted'
              data-openai-degraded-restricted='true'
              className={cn(
                'inline-flex shrink-0 items-center gap-1 rounded-full border border-amber-500/40 bg-amber-500/15 font-mono font-semibold text-amber-700 dark:text-amber-300',
                compact
                  ? 'px-1.5 py-0 text-[10.5px] leading-[1.5]'
                  : 'px-2 py-0.5 text-xs',
                className
              )}
            >
              受限待恢复
            </span>
          </TooltipTrigger>
          <TooltipContent className='max-w-xs whitespace-pre-line'>
            {tip}
          </TooltipContent>
        </Tooltip>
      )
    }
    if (!showUnknown) return null
    const tip = degradationTooltip(deg)
    return (
      <Tooltip>
        <TooltipTrigger asChild>
          <span
            data-openai-degradation='unknown'
            className={cn(
              'inline-flex shrink-0 items-center rounded-full border border-border/70 bg-muted/60 font-mono text-muted-foreground',
              compact ? 'px-1.5 py-0 text-[10.5px]' : 'px-2 py-0.5 text-xs',
              className
            )}
          >
            未探测
          </span>
        </TooltipTrigger>
        <TooltipContent className='max-w-xs whitespace-pre-line'>
          {tip}
        </TooltipContent>
      </Tooltip>
    )
  }

  const degraded = status === 'degraded'
  const label = degraded ? 'degraded' : 'normal'
  const tip = degradationTooltip(deg)

  return (
    <Tooltip>
      <TooltipTrigger asChild>
        <span
          data-openai-degradation={label}
          data-openai-degraded-restricted={deg?.restricted ? 'true' : undefined}
          className={cn(
            'inline-flex shrink-0 items-center gap-1 rounded-full border font-mono font-semibold',
            compact
              ? 'px-1.5 py-0 text-[10.5px] leading-[1.5]'
              : 'px-2 py-0.5 text-xs',
            degraded
              ? 'border-[color:color-mix(in_oklch,var(--status-bad)_35%,transparent)] bg-[color:var(--status-bad-bg)] text-[color:var(--status-bad)]'
              : 'border-[color:color-mix(in_oklch,var(--status-ok)_35%,transparent)] bg-[color:var(--status-ok-bg)] text-[color:var(--status-ok)]',
            className
          )}
        >
          {label}
          {degraded && deg && deg.consecutive_degraded > 0 ? (
            <span className='opacity-80'>×{deg.consecutive_degraded}</span>
          ) : null}
          {deg?.restricted ? <span className='opacity-90'>·受限</span> : null}
        </span>
      </TooltipTrigger>
      <TooltipContent className='max-w-xs whitespace-pre-line'>
        {tip}
      </TooltipContent>
    </Tooltip>
  )
}
