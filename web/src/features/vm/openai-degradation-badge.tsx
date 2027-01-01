import type { Vm } from '@/types/panel-vm'
import { ImageIcon } from 'lucide-react'
import { cn } from '@/lib/utils'
import { isCodexVm } from '@/lib/vm-kind'
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from '@/components/ui/tooltip'
import {
  DEGRADATION_LABEL,
  DEGRADATION_TONE,
  RESTRICTED_CLEARED_TEXT,
  activeRecoveryWarmup,
  degradationKey,
} from './openai-degradation-state'
import { degradationTooltip } from './openai-degradation-tooltip'

/**
 * Codex 槽位的模型降级徽章：主标签按 受限 > 降级 > 正常 > 模型未探测 取最高；
 * 计数写「降智信号 x/阈值」；按钮可聚焦，键盘也能打开 tooltip。
 */
export function OpenAiDegradationBadge({
  vm,
  compact = false,
  className,
}: {
  vm: Vm
  compact?: boolean
  className?: string
}) {
  if (!isCodexVm(vm)) return null
  const deg = vm.openai_degradation ?? null
  const key = degradationKey(deg)
  const count = deg?.consecutive_degraded ?? 0
  const threshold = deg?.degraded_threshold
  const showCount =
    threshold != null &&
    (count > 0 || key === 'restricted' || key === 'degraded')
  const restrictedCleared = key === 'restricted' && count === 0
  const warmup = activeRecoveryWarmup(deg)

  return (
    <>
      <Tooltip>
        <TooltipTrigger asChild>
          <button
            type='button'
            data-openai-degradation={key}
            data-openai-degraded-restricted={
              key === 'restricted' ? 'true' : undefined
            }
            className={cn(
              'relative z-[1] inline-flex shrink-0 cursor-help items-center gap-1 rounded-full border font-semibold whitespace-nowrap outline-none',
              'focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-offset-1 focus-visible:ring-offset-background',
              compact
                ? 'px-1.5 py-0 text-[10.5px] leading-[1.5]'
                : 'px-2 py-0.5 text-xs',
              DEGRADATION_TONE[key],
              className
            )}
          >
            {DEGRADATION_LABEL[key]}
            {showCount ? (
              <span className='font-medium tabular-nums opacity-90'>
                · <span data-count-prefix=''>降智信号 </span>
                {count}/{threshold}
              </span>
            ) : null}
          </button>
        </TooltipTrigger>
        <TooltipContent className='max-w-xs whitespace-pre-line'>
          {degradationTooltip(deg)}
        </TooltipContent>
      </Tooltip>
      {key === 'restricted' && deg?.image_key_available != null ? (
        <span
          data-openai-image-key={deg.image_key_available}
          title={
            deg.image_key_available
              ? '受限期间暂停文本请求，仍可生图'
              : '受限期间暂停文本和生图请求，仍可复测'
          }
          className={cn(
            'inline-flex shrink-0 items-center gap-1 rounded-full border font-medium whitespace-nowrap',
            deg.image_key_available
              ? 'border-sky-500/40 bg-sky-500/10 text-sky-800 dark:text-sky-300'
              : DEGRADATION_TONE.restricted,
            compact
              ? 'px-1.5 py-0 text-[10.5px] leading-[1.5]'
              : 'px-2 py-0.5 text-[11px]'
          )}
        >
          <ImageIcon className='size-3' aria-hidden='true' />
          {deg.image_key_available ? '生图可用' : '生图暂停'}
        </span>
      ) : null}
      {warmup ? (
        <span
          data-openai-recovery-warmup='true'
          title={`恢复预热中（并发 ${warmup.maxConcurrency}，剩余 ${warmup.remainingLabel}），到期自动恢复原并发`}
          className={cn(
            'inline-flex shrink-0 items-center gap-1 rounded-full border border-sky-500/40 bg-sky-500/10 font-medium whitespace-nowrap text-sky-800 tabular-nums dark:text-sky-300',
            compact
              ? 'px-1.5 py-0 text-[10.5px] leading-[1.5]'
              : 'px-2 py-0.5 text-[11px]'
          )}
        >
          预热限 {warmup.maxConcurrency} 并发 · 剩 {warmup.remainingLabel}
        </span>
      ) : null}
      {restrictedCleared && !compact ? (
        <span
          data-openai-restricted-cleared='true'
          className='text-[11px] text-amber-800 dark:text-amber-300'
        >
          {RESTRICTED_CLEARED_TEXT}
        </span>
      ) : null}
    </>
  )
}
