import { useEffect, useRef, useState } from 'react'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import type { Vm } from '@/types/panel-vm'
import { Tag, Undo2, UserRoundPlus } from 'lucide-react'
import { toast } from 'sonner'
import { Button } from '@/components/ui/button'
import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/card'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { SupplierBadge } from '@/features/afo/supplier-badge'
import { SupplierTagDialog } from '@/features/afo/supplier-tag-dialog'
import { meQueryOptions } from '@/features/auth/queries'
import {
  GEMINI_INVENTORY_KEY,
  useTrackedGeminiMutation,
} from '@/features/import/gemini-operations'
import { dashboardQueryOptions } from '@/features/overview/queries'
import { usersQueryOptions } from '@/features/users/queries'
import { Field } from '@/features/vm/detail-section-primitives'
import { vmQueryOptions, vmsListQueryOptions } from '@/features/vm/queries'
import { VmAssignOwnerDialog } from '@/features/vm/vm-assign-owner-dialog'
import {
  canReclaimVm,
  patchVmOwner,
  resolveOwnerUsername,
  vmOriginLabel,
} from '@/features/vm/vm-owner'

/** 完整详情页（不在 VmActionsProvider 内）上的 admin 属主操作。 */
export function VmOwnerAdminCard({ vm }: { vm: Vm }) {
  const me = useQuery(meQueryOptions())
  const admin = me.data?.role === 'admin'
  const users = useQuery({
    ...usersQueryOptions(),
    enabled: admin,
    staleTime: 60_000,
  })
  const qc = useQueryClient()
  const [target, setTarget] = useState<{
    action: 'assign' | 'reclaim'
    id: string
    owner: string | null
  } | null>(null)
  const owner = vm.owner_user_id ?? null
  const changed =
    vm.gemini && target && (target.id !== vm.id || target.owner !== owner)
  const saving = useRef(false)
  const assignTrigger = useRef<HTMLButtonElement>(null)
  const reclaimTrigger = useRef<HTMLButtonElement>(null)
  const [supplierOpen, setSupplierOpen] = useState(false)
  const supplierTrigger = useRef<HTMLButtonElement>(null)

  const invalidate = async () => {
    await Promise.all([
      qc.invalidateQueries({
        queryKey: vm.gemini
          ? GEMINI_INVENTORY_KEY
          : vmQueryOptions(vm.id).queryKey,
      }),
      qc.invalidateQueries({ queryKey: vmsListQueryOptions().queryKey }),
      qc.invalidateQueries({ queryKey: dashboardQueryOptions().queryKey }),
    ])
  }

  const { mutate, isPending } = useTrackedGeminiMutation({
    write: (userId: string | null) => (userId ? '分配给租户' : '收回进平台池'),
    mutationFn: (user_id: string | null) =>
      patchVmOwner(vm.id, user_id, Boolean(vm.gemini)),
    onSuccess: async (_data, user_id) => {
      toast.success(user_id ? '已分配给租户' : '已收回进平台池')
      if (!vm.gemini) setTarget(null)
      await invalidate()
      if (vm.gemini) setTarget(null)
    },
    onError: (error: Error) => toast.error(error.message),
    onSettled: () => {
      saving.current = false
    },
  })
  useEffect(() => {
    if (!changed || isPending || saving.current) return
    setTarget(null)
    toast.warning('当前属主已变化，请核对后重新操作。')
  }, [changed, isPending])
  const setOwner = (userId: string | null) => {
    if (!target || changed || saving.current || isPending) return
    saving.current = true
    mutate(userId)
  }
  const close = (open: boolean) => {
    if (!open && (!vm.gemini || (!saving.current && !isPending)))
      setTarget(null)
  }

  if (!admin) return null

  return (
    <>
      <Card>
        <CardHeader className='pb-2'>
          <CardTitle className='text-sm'>租户属主</CardTitle>
        </CardHeader>
        <CardContent className='space-y-3 pt-0'>
          <Field label='当前属主'>
            <span className='text-xs'>
              {resolveOwnerUsername(vm.owner_user_id, users.data?.items)}
            </span>
          </Field>
          <Field label='来源'>
            <span className='text-xs text-muted-foreground'>
              {vmOriginLabel(vm.origin)}
            </span>
          </Field>
          <Field label='供应商标记'>
            <SupplierBadge
              vm={vm}
              showUntagged
              onClick={() => setSupplierOpen(true)}
            />
          </Field>
          <div className='flex flex-wrap gap-2'>
            <Button
              ref={assignTrigger}
              size='sm'
              variant='outline'
              disabled={isPending}
              onClick={() => setTarget({ action: 'assign', id: vm.id, owner })}
            >
              <UserRoundPlus /> 分配给租户
            </Button>
            <Button
              ref={supplierTrigger}
              size='sm'
              variant='outline'
              disabled={isPending}
              onClick={() => setSupplierOpen(true)}
            >
              <Tag /> 标记供应商
            </Button>
            {canReclaimVm(vm) ? (
              <Button
                ref={reclaimTrigger}
                size='sm'
                variant='outline'
                disabled={isPending}
                onClick={() =>
                  setTarget({ action: 'reclaim', id: vm.id, owner })
                }
              >
                <Undo2 /> 收回
              </Button>
            ) : null}
          </div>
        </CardContent>
      </Card>
      <VmAssignOwnerDialog
        vm={vm}
        open={target?.action === 'assign'}
        returnFocusRef={vm.gemini ? assignTrigger : undefined}
        pending={isPending || Boolean(changed)}
        onOpenChange={close}
        onConfirm={(userId) => setOwner(userId)}
      />
      <SupplierTagDialog
        vm={vm}
        preserveDraft={Boolean(vm.gemini)}
        returnFocusRef={vm.gemini ? supplierTrigger : undefined}
        open={supplierOpen}
        onOpenChange={setSupplierOpen}
      />
      <ConfirmDialog
        open={target?.action === 'reclaim'}
        onOpenChange={close}
        disabled={Boolean(changed) || !canReclaimVm(vm)}
        returnFocusRef={
          vm.gemini
            ? {
                get current() {
                  return reclaimTrigger.current ?? assignTrigger.current
                },
              }
            : undefined
        }
        title='收回槽位'
        desc={
          <>
            将把 <span className='font-mono'>{vm.id}</span> 收回平台池，当前租户
            {vm.gemini
              ? ` ${resolveOwnerUsername(target?.owner, users.data?.items)} `
              : ''}
            将不再看到该槽。
          </>
        }
        cancelBtnText='取消'
        confirmText='确认收回'
        destructive
        isLoading={isPending}
        handleConfirm={() => setOwner(null)}
      />
    </>
  )
}
