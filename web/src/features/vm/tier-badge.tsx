import type { Vm } from '@/types/panel-vm'
import { tierVisual } from '@/lib/tier-visual'
import { cn } from '@/lib/utils'
import { claudeTier } from '@/lib/vm-status'

export function TierBadge({ vm, className }: { vm: Vm; className?: string }) {
  const skin = tierVisual(vm)
  if (skin.key === 'none') return null
  return (
    <span
      className={cn(
        'inline-flex h-[18px] shrink-0 items-center rounded-[5px] px-1.5 text-[10px] leading-none font-bold tracking-[0.04em] uppercase',
        skin.badge,
        className
      )}
    >
      {claudeTier(vm).label}
    </span>
  )
}
