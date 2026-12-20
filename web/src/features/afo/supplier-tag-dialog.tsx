import { useEffect, useState, type RefObject } from 'react'
import { useMutation, useQueryClient } from '@tanstack/react-query'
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
import { GEMINI_INVENTORY_KEY } from '@/features/import/gemini-operations'
import { dashboardQueryOptions } from '@/features/overview/queries'
import { vmQueryOptions, vmsListQueryOptions } from '@/features/vm/queries'
import { patchSlotSupplier, type SupplierPatchInput } from './api'
import { supplierOfSlot } from './types'

export function SupplierTagDialog({
  vm,
  open,
  onOpenChange,
  preserveDraft = false,
  returnFocusRef,
}: {
  vm: Vm | null
  open: boolean
  onOpenChange: (open: boolean) => void
  preserveDraft?: boolean
  returnFocusRef?: RefObject<HTMLElement | null>
}) {
  const qc = useQueryClient()
  const existing = vm ? supplierOfSlot(vm) : null
  const [draft, setDraft] = useState<{
    id?: string
    name?: string
    email?: string
    tier?: string
  }>({})
  const supplierId =
    draft.id ?? (existing?.supplier_id || vm?.owner_user_id || '')
  const supplierName = draft.name ?? existing?.supplier_name ?? ''
  const supplierEmail = draft.email ?? existing?.supplier_email ?? ''
  const supplierTier = draft.tier ?? existing?.supplier_tier ?? ''

  // Gemini 详情定时更新库存。只保留当前环境已改过的字段，其余字段跟随库存。
  const source = preserveDraft ? vm?.id : vm
  const visible = preserveDraft || open
  useEffect(() => {
    if (visible) setDraft({})
  }, [visible, source])

  const { mutate: saveTag, isPending } = useMutation({
    mutationFn: (payload: SupplierPatchInput) => {
      if (!vm) throw new Error('missing slot')
      return patchSlotSupplier(vm, payload)
    },
    onSuccess: async (_data, payload) => {
      toast.success(payload.supplier ? '已更新供应商标记' : '已清除供应商标记')
      if (preserveDraft) setDraft({})
      onOpenChange(false)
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
    onError: (err: Error) => toast.error(err.message || '保存供应商标记失败'),
  })

  if (!vm) return null

  const trimmedId = supplierId.trim()
  const handleSave = () => {
    if (!trimmedId) {
      toast.error('请填写供应商 ID')
      return
    }
    saveTag({
      supplier: {
        supplier_id: trimmedId,
        supplier_name: supplierName.trim() || null,
        supplier_email: supplierEmail.trim() || null,
        supplier_tier: supplierTier.trim() || null,
        external_source: existing?.external_source || 'manual',
      },
    })
  }

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent
        className='sm:max-w-md'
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
        <div className='grid gap-3 py-1'>
          <div className='grid gap-1.5'>
            <Label htmlFor='afo-supplier-id'>供应商 ID *</Label>
            <Input
              id='afo-supplier-id'
              placeholder='例如 sup-001 或 AFO 供应商 ID'
              value={supplierId}
              onChange={(e) => setDraft({ ...draft, id: e.target.value })}
              disabled={isPending}
              autoFocus
            />
          </div>
          <div className='grid gap-1.5'>
            <Label htmlFor='afo-supplier-name'>供应商名称</Label>
            <Input
              id='afo-supplier-name'
              placeholder='例如 供应商 A / 渠道简称'
              value={supplierName}
              onChange={(e) => setDraft({ ...draft, name: e.target.value })}
              disabled={isPending}
            />
          </div>
          <div className='grid grid-cols-2 gap-3'>
            <div className='grid gap-1.5'>
              <Label htmlFor='afo-supplier-email'>联系邮箱（可选）</Label>
              <Input
                id='afo-supplier-email'
                placeholder='name@example.com'
                value={supplierEmail}
                onChange={(e) => setDraft({ ...draft, email: e.target.value })}
                disabled={isPending}
              />
            </div>
            <div className='grid gap-1.5'>
              <Label htmlFor='afo-supplier-tier'>等级 / 分组（可选）</Label>
              <Input
                id='afo-supplier-tier'
                placeholder='例如 vip / partner'
                value={supplierTier}
                onChange={(e) => setDraft({ ...draft, tier: e.target.value })}
                disabled={isPending}
              />
            </div>
          </div>
        </div>
        <DialogFooter className='gap-2 sm:justify-between'>
          {existing ? (
            <Button
              type='button'
              variant='destructive'
              size='sm'
              disabled={isPending}
              onClick={() => saveTag({ supplier: null })}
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
                if (preserveDraft) setDraft({})
                onOpenChange(false)
              }}
            >
              取消
            </Button>
            <Button
              type='button'
              size='sm'
              disabled={isPending || !trimmedId}
              onClick={handleSave}
            >
              保存标记
            </Button>
          </div>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}
