import { useRef, useState, type RefObject } from 'react'
import { useQueryClient } from '@tanstack/react-query'
import type { Vm } from '@/types/panel-vm'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { consumeSubmitEnter } from '@/lib/submit-enter'
import { Input } from '@/components/ui/input'
import {
  geminiResource,
  useGeminiBusy,
  useGeminiMutation,
  useGeminiWrite,
} from '@/features/import/gemini-operations'
import { DeleteActiveVmHint } from './delete-active-hint'
import { completeGeminiDeletion, type VmDeleteResult } from './delete-vm'
import { PendingVmWrite } from './pending-vm-write'
import { VmConfirmDialog } from './vm-confirm-dialog'

export function GeminiDeleteDialog({
  vm,
  open,
  onClose,
  onDeleted,
  returnFocusRef,
}: {
  vm: Vm
  open: boolean
  onClose: () => void
  onDeleted: () => void
  returnFocusRef: RefObject<HTMLElement | null>
}) {
  const client = useQueryClient()
  const [proof, setProof] = useState('')
  const input = useRef<HTMLInputElement>(null)
  const busy = useGeminiBusy()
  const tracked = useGeminiWrite()
  const remove = useGeminiMutation({
    write: '删除环境',
    mutationFn: () =>
      api<VmDeleteResult>(geminiResource(vm.id), { method: 'DELETE' }),
    onSuccess: (result) => {
      void completeGeminiDeletion(client, result, vm.id)
    },
    onError: () => {
      if (!tracked) toast.error(`删除 Gemini 环境 ${vm.id} 失败`)
    },
  })
  const blocked = !open || busy || remove.isPending || proof.trim() !== vm.id
  const submit = () => {
    if (!blocked) remove.mutate(undefined, { onSuccess: onDeleted })
  }
  return (
    <VmConfirmDialog
      vm={vm}
      error={remove.error}
      open={open}
      onOpenChange={(next) => {
        if (next || remove.isPending) return
        setProof('')
        remove.reset()
        onClose()
      }}
      title={`删除 Gemini 环境 ${vm.name || vm.id}`}
      desc={<DeleteActiveVmHint target={vm} vms={[]} />}
      confirmText='删除环境'
      destructive
      disabled={blocked}
      isLoading={remove.isPending}
      initialFocusRef={input}
      returnFocusRef={returnFocusRef}
      handleConfirm={submit}
    >
      {!tracked && remove.isPending ? (
        <PendingVmWrite action={`删除 Gemini 环境 ${vm.id}`} />
      ) : null}
      <label className='block space-y-2 text-sm'>
        输入环境 ID <code>{vm.id}</code> 确认删除本地凭据、代理座位与调度绑定
        <Input
          ref={input}
          aria-label='确认 ID'
          autoComplete='off'
          spellCheck={false}
          value={proof}
          disabled={remove.isPending}
          placeholder={vm.id}
          onChange={(e) => setProof(e.target.value)}
          onKeyDown={(event) => {
            if (consumeSubmitEnter(event)) submit()
          }}
        />
      </label>
    </VmConfirmDialog>
  )
}
