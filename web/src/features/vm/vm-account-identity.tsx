import type { Vm } from '@/types/panel-vm'
import ClaudeColor from '@lobehub/icons/es/Claude/components/Color'
import GeminiColor from '@lobehub/icons/es/Gemini/components/Color'
import OpenAI from '@lobehub/icons/es/OpenAI/components/Mono'
import { cn } from '@/lib/utils'
import { isCodexVm } from '@/lib/vm-kind'

export function PlatformMark({ vm }: { vm: Vm }) {
  const gpt = isCodexVm(vm)
  const Icon = vm.gemini ? GeminiColor : gpt ? OpenAI : ClaudeColor
  const label = vm.gemini ? 'Gemini' : gpt ? 'openai' : 'anthropic'
  return (
    <span
      className='inline-flex size-4 shrink-0 items-center justify-center'
      role='img'
      aria-label={label}
      title={label}
    >
      <Icon className='size-4' aria-hidden />
    </span>
  )
}

export function SlotCodeBadge({
  code,
  className,
}: {
  code: string
  className?: string
}) {
  if (!code) return null
  return (
    <span
      data-slot-code={code}
      className={cn(
        // 至少留 8 个字符宽（vm-c-103），上下各行的编号和后面的文字才对得齐。
        'inline-block min-w-[calc(8ch+10px)] shrink-0 rounded-[4px] border border-border/70 bg-muted/60 px-1 py-px text-center font-mono text-[10.5px] leading-[1.4] font-medium text-muted-foreground tabular-nums',
        className
      )}
    >
      {code}
    </span>
  )
}
