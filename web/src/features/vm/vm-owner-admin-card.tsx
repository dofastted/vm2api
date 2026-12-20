import { useRef, useState } from 'react'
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
  const [assignOpen, setAssignOpen] = useState(false)
  const [supplierOpen, setSupplierOpen] = useState(false)
  const supplierTrigger = useRef<HTMLButtonElement>(null)
  const [reclaimOpen, setReclaimOpen] = useState(false)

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

  const { mutate: setOwner, isPending } = useTrackedGeminiMutation({
    write: (userId: string | null) => (userId ? '分配给租户' : '收回进平台池'),
    mutationFn: (user_id: string | null) =>
      patchVmOwner(vm.id, user_id, Boolean(vm.gemini)),
    onSuccess: async (_data, user_id) => {
      toast.success(user_id ? '已分配给租户' : '已收回进平台池')
      setAssignOpen(false)
      setReclaimOpen(false)
      await invalidate()
    },
    onError: (error: Error) => toast.error(error.message),
  })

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
              size='sm'
              variant='outline'
              disabled={isPending}
              onClick={() => setAssignOpen(true)}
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
                size='sm'
                variant='outline'
                disabled={isPending}
                onClick={() => setReclaimOpen(true)}
              >
                <Undo2 /> 收回
              </Button>
            ) : null}
          </div>
        </CardContent>
      </Card>
      <VmAssignOwnerDialog
        vm={vm}
        open={assignOpen}
        pending={isPending}
        onOpenChange={setAssignOpen}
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
        open={reclaimOpen}
        onOpenChange={setReclaimOpen}
        title='收回槽位'
        desc={
          <>
            将把 <span className='font-mono'>{vm.id}</span>{' '}
            收回平台池，当前租户将不再看到该槽。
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
