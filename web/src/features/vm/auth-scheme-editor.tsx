import { useState, useRef } from 'react'
import { useQueryClient } from '@tanstack/react-query'
import type { AuthScheme, Vm } from '@/types/panel-vm'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import {
  authSchemeLabel,
  authSchemeOf,
  credTypeOf,
  defaultAuthScheme,
  normalizeAuthScheme,
} from '@/lib/cred-type'
import { isRemoteVm } from '@/lib/vm-kind'
import { Button } from '@/components/ui/button'
import { Label } from '@/components/ui/label'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { dashboardQueryOptions } from '@/features/overview/queries'
import { vmQueryOptions, slotAccount } from '@/features/vm/queries'
import { useVmPerms } from '@/features/vm/vm-perms'
import { useVmWrite, useBoundConfirm } from './use-vm-write'
import { VmDialog } from './vm-dialog'
import { VmDialogActions } from './vm-dialog-actions'

/** 「跟随凭证类型默认」在 select 里的哨兵值 —— 提交时翻译成空串。 */
const FOLLOW = 'follow'

export function AuthSchemeEditor({ vm }: { vm: Vm }) {
  const qc = useQueryClient()
  const trigger = useRef<HTMLButtonElement>(null)
  // null 不是异常，只表示「从未显式设置，跟随默认」
  const explicit = normalizeAuthScheme(vm.auth_scheme)
  const effective = authSchemeOf(vm)
  const fallback = defaultAuthScheme(credTypeOf(vm))
  const account = JSON.stringify(slotAccount(vm))
  const [previous, setPrevious] = useState(account)
  const [draft, setValue] = useState<string | null>(null)
  if (account !== previous) {
    setPrevious(account)
    setValue(null)
  }
  const value = draft ?? explicit ?? FOLLOW
  const canEdit = useVmPerms().admin

  const save = useVmWrite(vm.id, '设置上游认证', {
    mutationFn: () =>
      api<Record<string, unknown>>(
        `/api/panel/vms/${encodeURIComponent(vm.id)}`,
        {
          method: 'PATCH',
          // 重置为默认必须发空串：后端判定是 `!= null`，
          // 发 null 会被当成「没传」进而 400。
          body: JSON.stringify({
            auth_scheme: value === FOLLOW ? '' : value,
          }),
        }
      ),
    onSuccess: () => {
      toast.success(
        value === FOLLOW
          ? `上游认证已重置为默认（${authSchemeLabel(fallback)}）`
          : `上游认证已切到 ${authSchemeLabel(value as AuthScheme)}`
      )
      // 后端写入的是规范化后的值，不能假设「写什么读回什么」——重新拉取为准
      qc.invalidateQueries({ queryKey: vmQueryOptions(vm.id).queryKey })
      qc.invalidateQueries({ queryKey: dashboardQueryOptions().queryKey })
      setValue(null)
      setOpen(false)
    },
    onError: (e: Error) => toast.error(e.message || '更新失败'),
  })

  const [open, setOpen] = useBoundConfirm(
    [slotAccount(vm), explicit, fallback],
    save.isPending
  )
  if (!canEdit || isRemoteVm(vm)) return null

  return (
    <>
      <Button
        ref={trigger}
        size='sm'
        variant='outline'
        onClick={() => setOpen(true)}
      >
        编辑
      </Button>
      <VmDialog
        vm={vm}
        title='上游认证方式'
        returnFocusRef={trigger}
        open={open}
        onOpenChange={setOpen}
      >
        <p className='text-muted-foreground'>
          决定发往 Anthropic 的凭证放在哪个请求头，两者互斥。
          这是排障/兼容开关，日常无需改动。
        </p>
        <div className='space-y-1.5'>
          <Label htmlFor='vm-auth-scheme'>请求头</Label>
          <Select
            value={value}
            onValueChange={setValue}
            disabled={save.isPending}
          >
            <SelectTrigger id='vm-auth-scheme'>
              <SelectValue />
            </SelectTrigger>
            <SelectContent>
              <SelectItem value={FOLLOW}>
                默认（跟随凭证类型 · {authSchemeLabel(fallback)}）
              </SelectItem>
              <SelectItem value='x_api_key'>
                {authSchemeLabel('x_api_key')}
              </SelectItem>
              <SelectItem value='authorization_bearer'>
                {authSchemeLabel('authorization_bearer')}
              </SelectItem>
            </SelectContent>
          </Select>
          <p className='text-xs text-muted-foreground'>
            当前生效：{authSchemeLabel(effective)}
            {explicit ? '（显式设置）' : '（跟随默认）'}
          </p>
        </div>
        <VmDialogActions pending={save.isPending}>
          <Button
            size='sm'
            variant='outline'
            disabled={save.isPending}
            onClick={() => {
              setValue(null)
              setOpen(false)
            }}
          >
            取消
          </Button>
          <Button
            size='sm'
            disabled={save.isPending}
            loading={save.isPending}
            onClick={() => save.mutate()}
          >
            {save.isPending ? '保存中…' : '保存'}
          </Button>
        </VmDialogActions>
      </VmDialog>
    </>
  )
}
