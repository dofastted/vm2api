import type { Vm } from '@/types/panel-vm'
import { cn } from '@/lib/utils'
import { isActiveVmPointer } from '@/features/vm/active-vm'

export function ActiveVmBadge({
  vm,
  className,
}: {
  vm: Vm | undefined
  className?: string
}) {
  if (!isActiveVmPointer(vm)) return null
  return (
    <span
      className={cn(
        'inline-flex shrink-0 items-center rounded px-1.5 py-0.5 text-[10px] leading-none font-semibold tracking-[0.02em] uppercase',
        'bg-[color:var(--tier-pro-bg)] text-[color:var(--tier-pro-solid)]',
        className
      )}
      title='当前活跃槽（active.json）；部分面板接口默认指向此槽'
    >
      Active
    </span>
  )
}
