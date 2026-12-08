import type { Vm } from '@/types/panel-vm'
import { Box, Cpu, Server } from 'lucide-react'
import { cn } from '@/lib/utils'
import { runtimeTypeLabel, runtimeTypeOf } from '@/features/vm/machine-spec'

/**
 * 槽位形态：宿主机 Rust 内核 (host) / 容器 (Docker) / 虚拟机 (KVM)。旧槽没有 runtime_type 时按容器。
 */
export function RuntimeChip({
  vm,
  className,
}: {
  vm: Pick<Vm, 'runtime_type' | 'runtime'>
  className?: string
}) {
  const type = runtimeTypeOf(vm)
  const host = type === 'host'
  const kvm = type === 'kvm'
  const label = runtimeTypeLabel(type)
  const Icon = host ? Server : kvm ? Cpu : Box
  return (
    <span
      className={cn(
        'inline-flex max-w-[10rem] shrink-0 items-center gap-1 rounded-[5px] border px-1.5 py-0.5 text-[10px] leading-none font-semibold tracking-[0.03em]',
        host
          ? 'border-emerald-500/40 bg-emerald-500/10 text-emerald-700 dark:text-emerald-300'
          : kvm
            ? 'border-primary/40 text-foreground'
            : 'border-border/70 text-muted-foreground',
        className
      )}
      title={
        host
          ? '宿主机 Rust 内核（无需容器 / 虚拟机）'
          : kvm
            ? 'KVM 虚拟机'
            : 'Docker 容器'
      }
    >
      <Icon className='size-2.5 shrink-0' aria-hidden='true' />
      <span className='truncate'>{label}</span>
    </span>
  )
}
