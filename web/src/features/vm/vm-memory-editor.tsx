import { useState, useRef } from 'react'
import { useQueryClient } from '@tanstack/react-query'
import type { Vm } from '@/types/panel-vm'
import { toast } from 'sonner'
import { patchVm } from '@/lib/api'
import { cn } from '@/lib/utils'
import { Button } from '@/components/ui/button'
import { Segmented } from '@/components/choice-tiles'
import { dashboardQueryOptions } from '@/features/overview/queries'
import {
  memoryRaiseOptions,
  memoryRaiseTarget,
  runtimeTypeOf,
  VM_MEMORY_LABELS,
  VM_MEMORY_OPTIONS,
  type VmMemoryOption,
} from '@/features/vm/machine-spec'
import { vmQueryOptions, vmsListQueryOptions } from '@/features/vm/queries'
import { useVmPerms } from '@/features/vm/vm-perms'
import { useVmWrite, useBoundConfirm } from './use-vm-write'
import type { VmDialog as Shell } from './vm-dialog'
import { VmDialogActions } from './vm-dialog-actions'

function configuredMemory(vm: Vm): VmMemoryOption | string {
  const raw =
    vm.machine?.memory || (vm.runtime?.memory as string | undefined) || '512m'
  return VM_MEMORY_OPTIONS.includes(raw as VmMemoryOption)
    ? (raw as VmMemoryOption)
    : String(raw)
}

export function VmMemoryBlockInner({
  vm,
  VmDialog,
}: {
  vm: Vm
  VmDialog: typeof Shell
}) {
  if (runtimeTypeOf(vm) !== 'docker') return null
  return <MemoryEditor vm={vm} VmDialog={VmDialog} />
}
function MemoryEditor({ vm, VmDialog }: { vm: Vm; VmDialog: typeof Shell }) {
  const current = configuredMemory(vm)
  const runtimeMem =
    typeof vm.runtime?.memory === 'string' ? vm.runtime.memory : null
  const canRaise = useVmPerms().admin
  const raiseIds = memoryRaiseOptions(String(current))
  const raiseOptions = raiseIds.map((id) => ({
    value: id,
    label: VM_MEMORY_LABELS[id],
  }))

  const trigger = useRef<HTMLButtonElement>(null)
  const [picked, setPicked] = useState<VmMemoryOption | null>(null)
  const target = memoryRaiseTarget(picked, raiseIds)
  const qc = useQueryClient()

  const save = useVmWrite(vm.id, '提升内存', {
    mutationFn: (memory: VmMemoryOption) =>
      patchVm<{ memory_raise?: { memory?: string } }>(vm.id, {
        machine: { memory },
      }),
    onSuccess: async (data) => {
      const applied = data?.memory_raise?.memory
      toast.success(applied ? `内存已提升至 ${applied}` : '内存已提升')
      await Promise.all([
        qc.invalidateQueries({ queryKey: vmsListQueryOptions().queryKey }),
        qc.invalidateQueries({ queryKey: vmQueryOptions(vm.id).queryKey }),
        qc.invalidateQueries({ queryKey: dashboardQueryOptions().queryKey }),
      ])
      setPicked(null)
      setOpen(false)
    },
    onError: (error: Error) => toast.error(error.message || '提升内存失败'),
  })

  const [open, setOpen] = useBoundConfirm(
    [vm.id, current, canRaise],
    save.isPending
  )
  if (!raiseOptions.length || !canRaise) {
    return (
      <div className='space-y-1 rounded-md border px-2.5 py-2 text-xs'>
        <div className='font-medium'>内存</div>
        <div className='text-muted-foreground'>
          配置 {VM_MEMORY_LABELS[current as VmMemoryOption] || current}
          {runtimeMem && runtimeMem !== current
            ? ` · 容器 ${VM_MEMORY_LABELS[runtimeMem as VmMemoryOption] || runtimeMem}`
            : ''}
          {raiseOptions.length ? '' : ' · 已是可选上限'}
        </div>
      </div>
    )
  }

  return (
    <div className='space-y-2 rounded-md border border-primary/20 bg-primary/5 px-2.5 py-2'>
      <div className='flex items-center justify-between gap-2'>
        <div className='min-w-0 text-xs'>
          <div className='font-medium'>内存</div>
          <div className='text-muted-foreground'>
            配置 {VM_MEMORY_LABELS[current as VmMemoryOption] || current}
            {runtimeMem && runtimeMem !== current
              ? ` · 容器 ${VM_MEMORY_LABELS[runtimeMem as VmMemoryOption] || runtimeMem}`
              : ''}
          </div>
        </div>
        <Button
          ref={trigger}
          type='button'
          size='sm'
          variant='outline'
          onClick={() => setOpen(true)}
        >
          提升
        </Button>
        <VmDialog
          vm={vm}
          title='提升容器内存'
          returnFocusRef={trigger}
          open={open}
          onOpenChange={setOpen}
        >
          <p className='text-muted-foreground'>
            在线执行 docker update，成功后才写入槽位配置。不支持降配或 KVM。
          </p>
          <div className='space-y-2'>
            <div className='text-xs text-muted-foreground'>
              当前 {VM_MEMORY_LABELS[current as VmMemoryOption] || current}
            </div>
            <Segmented
              label='目标内存'
              value={target || raiseOptions[0].value}
              onChange={(v) => setPicked(v as VmMemoryOption)}
              options={raiseOptions}
            />
          </div>
          <VmDialogActions pending={save.isPending}>
            <Button
              type='button'
              loading={save.isPending}
              disabled={!target || save.isPending}
              onClick={() => target && save.mutate(target)}
            >
              {save.isPending ? '应用中…' : '确认提升'}
            </Button>
          </VmDialogActions>
        </VmDialog>
      </div>
      <p className={cn('text-[11px] text-muted-foreground')}>
        仅可上调；memory-swap 与 memory 同步，不重建容器。
      </p>
    </div>
  )
}
