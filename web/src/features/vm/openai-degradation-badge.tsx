import type { OpenAiDegradationState, Vm } from '@/types/panel-vm'
import { fmtAgo } from '@/lib/format'
import { cn } from '@/lib/utils'
import { isCodexVm } from '@/lib/vm-kind'
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from '@/components/ui/tooltip'

function sourceLabel(source?: string | null): string | null {
  switch (source) {
    case 'passive':
      return '被动流量检测'
    case 'audio_probe':
      return '音频探针'
    case 'manual_recover':
      return '手动恢复'
    default:
      return source || null
  }
}

function degradationTooltip(
  deg: OpenAiDegradationState | null | undefined
): string {
  if (!deg) return '尚未执行 OpenAI 降级探测'
  const lines: string[] = []
  if (deg.status === 'degraded') {
    lines.push(`模型降级（连续 ${deg.consecutive_degraded} 次）`)
  } else if (deg.status === 'normal') {
    lines.push(
      deg.detection_source === 'passive'
        ? '模型正常（被动流量指纹正常）'
        : '模型正常（音频探针通过）'
    )
  } else {
    lines.push('尚未完成有效降级探测')
  }
  if (deg.restricted) {
    lines.push('已置入受限状态（需手动恢复；测试与生图密钥不受影响）')
  }
  const src = sourceLabel(deg.detection_source)
  if (src) lines.push(`检测来源：${src}`)
  if (deg.last_model) lines.push(`模型：${deg.last_model}`)
  if (deg.last_probe_detail) lines.push(`最近结果：${deg.last_probe_detail}`)
  if (deg.last_action && deg.last_action !== '-') {
    lines.push(`最近动作：${deg.last_action}`)
  }
  if (deg.last_probe_at) {
    lines.push(`最近检测：${fmtAgo(deg.last_probe_at)}`)
  }
  if (deg.last_error) {
    lines.push(
      `最近瞬时错误：${deg.last_error}${deg.last_error_at ? ` (${fmtAgo(deg.last_error_at)})` : ''}`
    )
  }
  return lines.join('\n')
}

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
