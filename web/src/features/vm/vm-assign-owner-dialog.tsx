import { useState, type RefObject } from 'react'
import { useQuery } from '@tanstack/react-query'
import type { Vm } from '@/types/panel-vm'
import { Button } from '@/components/ui/button'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { usersQueryOptions } from '@/features/users/queries'
import {
  assignableUsers,
  resolveOwnerUsername,
  vmOriginLabel,
} from '@/features/vm/vm-owner'
import { VmDialog } from './vm-dialog'
import { VmDialogActions } from './vm-dialog-actions'

export function VmAssignOwnerDialog({
  vm,
  open,
  pending,
  returnFocusRef,
  onOpenChange,
  onConfirm,
}: {
  vm: Vm | null
  open: boolean
  pending?: boolean
  returnFocusRef?: RefObject<HTMLElement | null>
  onOpenChange: (open: boolean) => void
  onConfirm: (userId: string) => void
}) {
  const users = useQuery({
    ...usersQueryOptions(),
    enabled: open,
  })
  const options = assignableUsers(users.data?.items)
  const [choice, setChoice] = useState<{
    id: string
    owner: Vm['owner_user_id']
    user: string
  } | null>(null)
  if (!vm) return null
  const owner = vm.owner_user_id
  const edited = choice?.id === vm.id && choice.owner === owner
  const selected = edited ? choice.user : owner
  const userId =
    selected && options.some((u) => u.id === selected)
      ? selected
      : edited
        ? ''
        : (options[0]?.id ?? '')
  const empty = !users.isLoading && options.length === 0
  return (
    <VmDialog
      vm={vm}
      open={open}
      onOpenChange={onOpenChange}
      returnFocusRef={returnFocusRef}
      title='分配给租户'
      closeLabel='取消'
    >
      <p>
        当前 {resolveOwnerUsername(vm.owner_user_id, users.data?.items)}（
        {vmOriginLabel(vm.origin)}）
      </p>
      <div className='space-y-2'>
        <Select
          value={userId}
          onValueChange={(user) => setChoice({ id: vm.id, owner, user })}
          disabled={pending || users.isLoading || empty}
        >
          <SelectTrigger aria-label='租户用户'>
            <SelectValue
              placeholder={
                users.isLoading
                  ? '加载用户…'
                  : empty
                    ? '无可用租户'
                    : '选择用户'
              }
            />
          </SelectTrigger>
          <SelectContent>
            {options.map((u) => (
              <SelectItem key={u.id} value={u.id}>
                {u.username}
              </SelectItem>
            ))}
          </SelectContent>
        </Select>
        {empty ? (
          <p className='text-xs text-muted-foreground'>
            请先在「用户」页创建启用的租户（role=user）账号。
          </p>
        ) : null}
      </div>
      <VmDialogActions pending={pending}>
        <Button
          loading={pending}
          disabled={!userId || users.isError}
          onClick={() => userId && onConfirm(userId)}
        >
          确认分配
        </Button>
      </VmDialogActions>
    </VmDialog>
  )
}
