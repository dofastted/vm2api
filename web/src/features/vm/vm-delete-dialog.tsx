import { useRef, useState, type RefObject } from 'react'
import { useMutation, useQueryClient } from '@tanstack/react-query'
import type { Vm } from '@/types/panel-vm'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { consumeSubmitEnter } from '@/lib/submit-enter'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { SlotIdentity } from '@/components/platform-chip'
import { planDeleteActiveVm } from './active-vm'
import { DeleteActiveVmHint, NodeGoneDeleteOption } from './delete-active-hint'
import {
  completeVmDeletion,
  useNodeGone,
  vmDeletePath,
  type VmDeleteResult,
} from './delete-vm'
import { vmQueryOptions, vmsListQueryOptions } from './queries'
import { VmConfirmDialog } from './vm-confirm-dialog'

export function VmDeleteDialog({
  vm,
  vms,
  onClose,
  onDeleted,
  returnFocusRef,
  showSlotCode,
}: {
  vm: Vm
  vms: Vm[]
  onClose: () => void
  onDeleted?: () => void
  returnFocusRef: RefObject<HTMLElement | null>
  showSlotCode?: boolean
}) {
  const qc = useQueryClient()
  const input = useRef<HTMLInputElement>(null)
  const [proof, setProof] = useState('')
  const [force, setForce] = useState(false)
  const gone = useNodeGone(vm)
  const plan = planDeleteActiveVm(vm, vms)
  const disabled = plan.kind === 'blocked' || proof.trim() !== vm.id
  const mutationKey = ['panel', 'vm', vm.id, 'delete'] as const
  const remove = useMutation({
    mutationKey,
    mutationFn: async ({
      switchTo,
      force,
    }: {
      switchTo?: string
      force: boolean
    }) => {
      if (switchTo) {
        await api(`/api/panel/vms/${encodeURIComponent(switchTo)}/activate`, {
          method: 'POST',
        })
      }
      return api<VmDeleteResult>(vmDeletePath(vm.id, force), {
        method: 'DELETE',
      })
    },
    onSuccess: async (data, { switchTo }) => {
      if (!onDeleted) onClose()
      await completeVmDeletion(
        qc,
        data,
        switchTo ? `已切换活跃到 ${switchTo} 并删除 ${vm.id}` : '已删除'
      )
    },
    onError: (error: Error, { switchTo }) => {
      toast.error(error.message)
      // 接管成功、删除失败时，重试前重新读取活跃指针。
      if (switchTo) {
        void qc.invalidateQueries({ queryKey: vmsListQueryOptions().queryKey })
        void qc.invalidateQueries({ queryKey: vmQueryOptions(vm.id).queryKey })
      }
    },
  })
  function submit() {
    if (disabled || remove.isPending || qc.isMutating({ mutationKey })) return
    // 只有仍挂载的确认框才能关闭或跳转，离页后完成的删除仍刷新缓存。
    remove.mutate(
      {
        switchTo: plan.kind === 'switch' ? plan.replacement.id : undefined,
        force: force && !!gone,
      },
      { onSuccess: onDeleted }
    )
  }
  return (
    <VmConfirmDialog
      vm={vm}
      open
      onOpenChange={(open) => !open && onClose()}
      title='删除'
      desc={
        <>
          <SlotIdentity vm={vm} compact showSlotCode={showSlotCode} />
          <DeleteActiveVmHint target={vm} vms={vms} force={force && !!gone} />
        </>
      }
      confirmText={plan.kind === 'switch' ? '切换活跃并删除' : '删除槽位'}
      disabled={disabled}
      isLoading={remove.isPending}
      initialFocusRef={input}
      returnFocusRef={returnFocusRef}
      handleConfirm={submit}
      error={remove.error}
    >
      <fieldset disabled={remove.isPending} className='min-w-0 space-y-3'>
        <NodeGoneDeleteOption
          gone={gone}
          checked={force}
          onCheckedChange={setForce}
        />
        <Label htmlFor='vm-delete-proof'>输入槽位 ID 确认删除</Label>
        <Input
          ref={input}
          id='vm-delete-proof'
          autoComplete='off'
          spellCheck={false}
          placeholder={vm.id}
          aria-label='确认 ID'
          value={proof}
          onChange={(e) => setProof(e.target.value)}
          onKeyDown={(event) => {
            if (consumeSubmitEnter(event)) submit()
          }}
        />
      </fieldset>
    </VmConfirmDialog>
  )
}
