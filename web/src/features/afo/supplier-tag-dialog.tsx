import { useEffect, useRef, useState, type RefObject } from 'react'
import { useQueryClient } from '@tanstack/react-query'
import type { Vm } from '@/types/panel-vm'
import { toast } from 'sonner'
import { Button } from '@/components/ui/button'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { ConfirmDialog } from '@/components/confirm-dialog'
import {
  GEMINI_INVENTORY_KEY,
  useGeminiWrite,
  trackedGeminiMutationOptions,
} from '@/features/import/gemini-operations'
import { dashboardQueryOptions } from '@/features/overview/queries'
import { vmQueryOptions, vmsListQueryOptions } from '@/features/vm/queries'
import { useVmWrite } from '@/features/vm/use-vm-write'
import { vmConfirmClass } from '@/features/vm/vm-confirm-dialog'
import { VmDialog } from '@/features/vm/vm-dialog'
import { VmDialogActions } from '@/features/vm/vm-dialog-actions'
import { patchSlotSupplier, type SupplierPatchInput } from './api'
import { supplierOfSlot, type SupplierTag } from './types'

function supplierFields(tag: SupplierTag | null, ownerId?: string | null) {
  return {
    id: tag?.supplier_id || ownerId || '',
    name: tag?.supplier_name ?? '',
    email: tag?.supplier_email ?? '',
    tier: tag?.supplier_tier ?? '',
  }
}

export function SupplierTagDialog({
  vm,
  open,
  onOpenChange,
  slotDialog = false,
  preserveDraft = false,
  returnFocusRef,
}: {
  vm: Vm | null
  open: boolean
  onOpenChange: (open: boolean) => void
  slotDialog?: boolean
  preserveDraft?: boolean
  returnFocusRef?: RefObject<HTMLElement | null>
}) {
  const qc = useQueryClient()
  const existing = vm ? supplierOfSlot(vm) : null
  type Fields = ReturnType<typeof supplierFields>
  const [draft, setDraft] = useState<Partial<Fields>>({})
  const [original, setOriginal] = useState<SupplierTag | null>(existing)
  const [originalDefault, setOriginalDefault] = useState('')
  const [clearTarget, setClearTarget] = useState<SupplierTag | null>(null)
  const clearReturn = useRef<HTMLElement | null>(null)
  const clearChanged = Boolean(
    clearTarget &&
    (existing?.supplier_id !== clearTarget.supplier_id ||
      existing.updated_at !== clearTarget.updated_at ||
      (slotDialog && JSON.stringify(existing) !== JSON.stringify(clearTarget)))
  )
  const content = useRef<HTMLDivElement>(null)
  const idInput = useRef<HTMLInputElement>(null)
  const saving = useRef(false)
  const edited = preserveDraft && Object.keys(draft).length > 0
  const removed = edited && !existing && original
  const defaultId = vm?.owner_user_id || ''
  const rebound = Boolean(
    slotDialog &&
    edited &&
    (existing
      ? JSON.stringify(existing) !== JSON.stringify(original)
      : !original && originalDefault !== defaultId)
  )
  const baseline = supplierFields(
    removed || rebound ? original : existing,
    rebound ? originalDefault : defaultId
  )
  const fields = { ...baseline, ...draft }
  const edit = (key: keyof Fields, value: string) => {
    if (slotDialog && !edited) {
      // 无标记时也要保存首次编辑所见的默认 ID，不能用后续轮询的属主拼接草稿。
      setOriginal(existing)
      setOriginalDefault(baseline.id)
    }
    const next = { ...draft, [key]: value }
    if (preserveDraft && value === baseline[key]) delete next[key]
    setDraft(next)
  }

  // Gemini 详情定时更新库存。只保留当前环境已改过的字段，其余字段跟随库存。
  const source = preserveDraft ? vm?.id : vm
  const visible = preserveDraft || open
  useEffect(() => {
    if (visible) {
      setDraft({})
      setOriginal(null)
    }
  }, [visible, source])
  useEffect(() => {
    if (!preserveDraft || !vm) return
    const current = supplierOfSlot(vm)
    if (!edited || (!slotDialog && current)) setOriginal(current)
  }, [preserveDraft, vm, edited, slotDialog])

  const { mutate, isPending, error, reset } = useVmWrite(
    slotDialog ? vm?.id : undefined,
    (payload: SupplierPatchInput) =>
      payload.supplier ? '保存供应商标记' : '清除供应商标记',
    trackedGeminiMutationOptions(useGeminiWrite(), {
      write: (payload: SupplierPatchInput) =>
        payload.supplier ? '保存供应商标记' : '清除供应商标记',
      mutationFn: (payload: SupplierPatchInput) => {
        if (!vm) throw new Error('missing slot')
        return patchSlotSupplier(vm, payload)
      },
      onSuccess: async (_data, payload) => {
        toast.success(
          payload.supplier ? '已更新供应商标记' : '已清除供应商标记'
        )
        if (!preserveDraft) onOpenChange(false)
        if (!vm) return
        await Promise.all([
          qc.invalidateQueries({ queryKey: vmsListQueryOptions().queryKey }),
          qc.invalidateQueries({ queryKey: vmQueryOptions(vm.id).queryKey }),
          qc.invalidateQueries({ queryKey: dashboardQueryOptions().queryKey }),
          ...(vm.gemini
            ? [qc.invalidateQueries({ queryKey: GEMINI_INVENTORY_KEY })]
            : []),
        ])
      },
      onError: (err: Error, payload) => {
        if (!preserveDraft || payload.supplier)
          toast.error(err.message || '保存供应商标记失败')
      },
    })
  )

  useEffect(() => {
    if (preserveDraft && isPending && !clearTarget)
      content.current?.focus({ preventScroll: true })
  }, [preserveDraft, isPending, clearTarget])

  useEffect(() => {
    // 清除成功后刷新库存也会移除原标记，此时由本次请求的回调负责关闭。
    if (!clearChanged || isPending || saving.current) return
    clearReturn.current = idInput.current
    setClearTarget(null)
    toast.info('供应商标记已变更，请核对后重新确认。')
  }, [clearChanged, isPending])

  if (!vm) return null

  const saveTag = (input: SupplierPatchInput) => {
    if (!preserveDraft) return mutate(input)
    if (saving.current || isPending) return
    saving.current = true
    // 每次提交的回调只随当前 mutation observer 生效，环境卸载后不再关窗。
    mutate(input, {
      onSuccess: () => {
        if (!input.supplier) {
          clearReturn.current = returnFocusRef?.current ?? null
          setClearTarget(null)
        }
        setDraft({})
        setOriginal(null)
        onOpenChange(false)
      },
      onSettled: () => {
        saving.current = false
      },
    })
  }
  const trimmedId = fields.id.trim()
  const handleSave = () => {
    if (rebound) return
    if (!trimmedId) {
      toast.error('请填写供应商 ID')
      return
    }
    saveTag({
      supplier: {
        supplier_id: trimmedId,
        supplier_name: fields.name.trim() || null,
        supplier_email: fields.email.trim() || null,
        supplier_tier: fields.tier.trim() || null,
        external_source: existing?.external_source || 'manual',
      },
    })
  }

  const body = (
    <>
      {rebound && (
        <div role='alert' className='space-y-2'>
          <p>
            {existing
              ? `供应商标记已变更为 ${existing.supplier_id}`
              : `槽位属主已变更，当前默认供应商 ID 为 ${defaultId || '空'}`}
            。下方仍是原草稿，请先核对新对象。
          </p>
          <Button
            type='button'
            size='sm'
            variant='outline'
            disabled={isPending}
            onClick={() => {
              setDraft({})
              setOriginal(existing)
              idInput.current?.focus()
            }}
          >
            放弃旧草稿并载入最新标记
          </Button>
        </div>
      )}
      {removed ? (
        <p role='alert' className='text-sm text-destructive'>
          原供应商标记已被删除。请核对草稿后重新创建标记，或取消以放弃修改。
        </p>
      ) : null}
      <div className='grid gap-3 py-1'>
        <div className='grid gap-1.5'>
          <Label htmlFor='afo-supplier-id'>供应商 ID *</Label>
          <Input
            id='afo-supplier-id'
            ref={idInput}
            placeholder='例如 sup-001 或 AFO 供应商 ID'
            value={fields.id}
            readOnly={rebound}
            onChange={(e) => edit('id', e.target.value)}
            disabled={isPending}
          />
        </div>
        <div className='grid gap-1.5'>
          <Label htmlFor='afo-supplier-name'>供应商名称</Label>
          <Input
            id='afo-supplier-name'
            placeholder='例如 供应商 A / 渠道简称'
            value={fields.name}
            readOnly={rebound}
            onChange={(e) => edit('name', e.target.value)}
            disabled={isPending}
          />
        </div>
        <div className='grid grid-cols-2 gap-3'>
          <div className='grid gap-1.5'>
            <Label htmlFor='afo-supplier-email'>联系邮箱（可选）</Label>
            <Input
              id='afo-supplier-email'
              placeholder='name@example.com'
              value={fields.email}
              readOnly={rebound}
              onChange={(e) => edit('email', e.target.value)}
              disabled={isPending}
            />
          </div>
          <div className='grid gap-1.5'>
            <Label htmlFor='afo-supplier-tier'>等级 / 分组（可选）</Label>
            <Input
              id='afo-supplier-tier'
              placeholder='例如 vip / partner'
              value={fields.tier}
              readOnly={rebound}
              onChange={(e) => edit('tier', e.target.value)}
              disabled={isPending}
            />
          </div>
        </div>
      </div>
    </>
  )
  const actions = (
    <>
      {existing ? (
        <Button
          type='button'
          variant={preserveDraft ? 'destructive-outline' : 'destructive'}
          size='sm'
          disabled={isPending || rebound}
          onClick={(event) => {
            if (!preserveDraft) return saveTag({ supplier: null })
            clearReturn.current = event.currentTarget
            reset()
            setClearTarget(existing)
          }}
        >
          清除标记
        </Button>
      ) : (
        <span />
      )}
      <div className='flex items-center gap-2'>
        <Button
          type='button'
          variant='outline'
          size='sm'
          disabled={isPending}
          onClick={() => {
            if (saving.current) return
            if (preserveDraft) setDraft({})
            onOpenChange(false)
          }}
        >
          取消
        </Button>
        <Button
          type='button'
          size='sm'
          loading={isPending}
          disabled={isPending || rebound || !trimmedId}
          onClick={handleSave}
        >
          {removed ? '重新创建标记' : '保存标记'}
        </Button>
      </div>
    </>
  )
  const confirm = (
    <>
      {preserveDraft ? (
        <ConfirmDialog
          className={slotDialog ? vmConfirmClass : undefined}
          open={Boolean(clearTarget)}
          title='清除供应商标记？'
          desc={`将移除 ${vm.name || vm.id} 的供应商标记 ${clearTarget?.supplier_id}。`}
          returnFocusRef={clearReturn}
          onOpenChange={(next) => {
            if (!next && !saving.current) setClearTarget(null)
          }}
          isLoading={isPending}
          disabled={!clearTarget || clearChanged}
          confirmText='确认清除'
          destructive
          handleConfirm={() => {
            if (clearTarget && !clearChanged) saveTag({ supplier: null })
          }}
        >
          {error ? (
            <p role='alert' className='text-sm text-destructive'>
              {error.message || '清除供应商标记失败，请重试。'}
            </p>
          ) : null}
        </ConfirmDialog>
      ) : null}
    </>
  )
  if (slotDialog)
    return (
      <VmDialog
        vm={vm}
        open={open}
        title='供应商归属标记'
        initialFocusRef={idInput}
        returnFocusRef={returnFocusRef}
        onOpenChange={(next) => {
          if (!saving.current) onOpenChange(next)
        }}
      >
        {body}
        <VmDialogActions pending={isPending}>{actions}</VmDialogActions>
        {confirm}
      </VmDialog>
    )
  return (
    <Dialog
      open={open}
      onOpenChange={(next) => {
        if (preserveDraft && saving.current) return
        onOpenChange(next)
      }}
    >
      <DialogContent
        ref={content}
        tabIndex={-1}
        className='sm:max-w-md'
        onOpenAutoFocus={(event) => {
          if (!idInput.current) return
          event.preventDefault()
          idInput.current.focus()
        }}
        showCloseButton={!preserveDraft || !isPending}
        onCloseAutoFocus={(event) => {
          if (!returnFocusRef?.current) return
          event.preventDefault()
          returnFocusRef.current.focus()
        }}
      >
        <DialogHeader>
          <DialogTitle>供应商归属标记</DialogTitle>
          <DialogDescription>
            为{vm.gemini ? ' Gemini 环境 ' : ' 槽位 '}
            <span className='font-mono font-medium text-foreground'>
              {vm.name || vm.id}
            </span>{' '}
            ({vm.id}) 设置或修改供应商标签。
          </DialogDescription>
        </DialogHeader>
        {body}
        <DialogFooter className='gap-2 sm:justify-between'>
          {actions}
        </DialogFooter>
      </DialogContent>
      {confirm}
    </Dialog>
  )
}
