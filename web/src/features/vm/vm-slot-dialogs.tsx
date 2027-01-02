import { useState, type RefObject } from 'react'
import { useMutation, useQueryClient } from '@tanstack/react-query'
import type { Vm } from '@/types/panel-vm'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { consumeSubmitEnter } from '@/lib/submit-enter'
import { Input } from '@/components/ui/input'
import { ChoiceTiles } from '@/components/choice-tiles'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { SlotIdentity } from '@/components/platform-chip'
import { geminiResource } from '@/features/import/gemini-operations'
import { planDeleteActiveVm } from '@/features/vm/active-vm'
import {
  DeleteActiveVmHint,
  NodeGoneDeleteOption,
} from '@/features/vm/delete-active-hint'
import {
  completeGeminiDeletion,
  completeVmDeletion,
  useNodeGone,
  vmDeletePath,
  type VmDeleteResult,
} from '@/features/vm/delete-vm'
import { vmsListQueryOptions } from '@/features/vm/queries'
import { resetNotice, VM_RESET_CHOICES } from './lifecycle/start-and-reset'

type SlotDialogProps = {
  target: Vm | null
  showSlotCode: boolean
  returnFocusRef: RefObject<HTMLElement | null>
  onClose: () => void
}

export function VmResetDialog({
  target,
  showSlotCode,
  returnFocusRef,
  onClose,
}: SlotDialogProps) {
  const qc = useQueryClient()
  const [resetMode, setResetMode] = useState<'keep' | 'traits'>('keep')
  const [resetInput, setResetInput] = useState('')
  const resetVm = useMutation({
    meta: { vmWrite: true },
    mutationFn: ({ id, mode }: { id: string; mode: 'keep' | 'traits' }) =>
      api(`/api/panel/vms/${encodeURIComponent(id)}/reset`, {
        method: 'POST',
        body: JSON.stringify({ mode }),
      }),
    onSuccess: async (data, { mode }) => {
      const notice = resetNotice(mode, undefined, data)
      toast[notice.level](notice.message)
      onClose()
      setResetInput('')
      await qc.invalidateQueries({ queryKey: vmsListQueryOptions().queryKey })
    },
    onError: (error: Error) => toast.error(error.message),
  })
  const submitReset = () =>
    target &&
    !resetVm.isPending &&
    resetInput.trim() === target.id &&
    resetVm.mutate({ id: target.id, mode: resetMode })

  return (
    <ConfirmDialog
      open={!!target}
      onOpenChange={(open) => {
        if (!open) {
          onClose()
          setResetInput('')
        }
      }}
      title='重建槽位'
      desc={
        target ? (
          <>
            <SlotTargetHead target={target} showSlotCode={showSlotCode} />
            <p className='mt-2'>换用当前 kernel 与 cli-node 重建容器。</p>
          </>
        ) : (
          ''
        )
      }
      confirmText={resetMode === 'keep' ? '保留原数据重建' : '重建新特征'}
      destructive={resetMode === 'traits'}
      disabled={resetInput.trim() !== target?.id}
      isLoading={resetVm.isPending}
      returnFocusRef={returnFocusRef}
      handleConfirm={submitReset}
    >
      <ChoiceTiles
        label='重建方式'
        value={resetMode}
        onChange={setResetMode}
        choices={VM_RESET_CHOICES}
      />
      <ConfirmIdInput
        placeholder={target?.id}
        value={resetInput}
        onChange={setResetInput}
        onSubmit={submitReset}
      />
    </ConfirmDialog>
  )
}

export function VmDeleteDialog({
  target,
  vms,
  showSlotCode,
  returnFocusRef,
  onClose,
}: SlotDialogProps & { vms: Vm[] }) {
  const qc = useQueryClient()
  const [deleteInput, setDeleteInput] = useState('')
  const [forceDelete, setForceDelete] = useState(false)
  const nodeGone = useNodeGone(target)
  const deleteVm = useMutation({
    meta: { vmWrite: true },
    mutationFn: async ({
      id,
      gemini,
      switchTo,
      force,
    }: {
      id: string
      gemini?: boolean
      switchTo?: string
      force?: boolean
    }) => {
      if (gemini) {
        return api<VmDeleteResult>(geminiResource(id), {
          method: 'DELETE',
        })
      }
      if (switchTo) {
        await api(`/api/panel/vms/${encodeURIComponent(switchTo)}/activate`, {
          method: 'POST',
        })
      }
      return api<VmDeleteResult>(vmDeletePath(id, force), {
        method: 'DELETE',
      })
    },
    onSuccess: async (data, { id, gemini, switchTo }) => {
      onClose()
      setDeleteInput('')
      setForceDelete(false)
      if (gemini) {
        await completeGeminiDeletion(qc, data, id)
        return
      }
      await completeVmDeletion(
        qc,
        data,
        switchTo ? `已切换活跃到 ${switchTo} 并删除 ${id}` : '已删除'
      )
    },
    onError: (error: Error) => toast.error(error.message),
  })
  const deletePlan = target
    ? planDeleteActiveVm(target, vms)
    : { kind: 'normal' as const }
  const deleteBlocked = deletePlan.kind === 'blocked'
  const deleteSwitchId =
    deletePlan.kind === 'switch' ? deletePlan.replacement.id : undefined

  const submitDelete = () =>
    target &&
    !deleteVm.isPending &&
    !deleteBlocked &&
    deleteInput.trim() === target.id &&
    deleteVm.mutate({
      id: target.id,
      gemini: Boolean(target.gemini),
      switchTo: deleteSwitchId,
      force: forceDelete && !!nodeGone,
    })

  return (
    <ConfirmDialog
      open={!!target}
      onOpenChange={(open) => {
        if (!open) {
          onClose()
          setDeleteInput('')
          setForceDelete(false)
        }
      }}
      title='删除'
      desc={
        target ? (
          <>
            <SlotTargetHead target={target} showSlotCode={showSlotCode} />
            <DeleteActiveVmHint
              target={target}
              vms={vms}
              force={forceDelete && !!nodeGone}
            />
          </>
        ) : (
          ''
        )
      }
      confirmText={deletePlan.kind === 'switch' ? '切换活跃并删除' : '删除'}
      destructive
      disabled={deleteBlocked || deleteInput.trim() !== target?.id}
      isLoading={deleteVm.isPending}
      returnFocusRef={returnFocusRef}
      handleConfirm={submitDelete}
    >
      <NodeGoneDeleteOption
        gone={nodeGone}
        checked={forceDelete}
        onCheckedChange={setForceDelete}
      />
      <ConfirmIdInput
        placeholder={target?.id}
        value={deleteInput}
        onChange={setDeleteInput}
        onSubmit={submitDelete}
      />
    </ConfirmDialog>
  )
}

function SlotTargetHead({
  target,
  showSlotCode,
}: {
  target: Vm
  showSlotCode: boolean
}) {
  return (
    <p className='flex min-w-0 items-center gap-1.5'>
      <SlotIdentity vm={target} compact showSlotCode={showSlotCode} />
      <span className='shrink-0 text-muted-foreground'>· {target.id}</span>
    </p>
  )
}

function ConfirmIdInput({
  placeholder,
  value,
  onChange,
  onSubmit,
}: {
  placeholder?: string
  value: string
  onChange: (value: string) => void
  onSubmit: () => void
}) {
  return (
    <Input
      autoComplete='off'
      spellCheck={false}
      placeholder={placeholder}
      aria-label='确认 ID'
      value={value}
      onChange={(e) => onChange(e.target.value)}
      onKeyDown={(event) => {
        if (consumeSubmitEnter(event)) onSubmit()
      }}
    />
  )
}
