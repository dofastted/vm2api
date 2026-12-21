import { useEffect, useRef, useState, type RefObject } from 'react'
import { useQueryClient } from '@tanstack/react-query'
import type { Vm } from '@/types/panel-vm'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { fmtExpiresAt } from '@/lib/format'
import {
  formatLocalCalendarDate,
  shiftCalendarDate,
  subscriptionDateInputValue,
} from '@/lib/subscription-expiry'
import { isCodexVm } from '@/lib/vm-kind'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { ConfirmDialog } from '@/components/confirm-dialog'
import {
  GEMINI_INVENTORY_KEY,
  type BeginGeminiWrite,
  type GeminiEnvironmentMutationResponse,
  geminiResource,
  syncGeminiEnvironment,
  unwrapGeminiEnvironment,
  trackedGeminiMutationOptions,
} from '@/features/import/gemini-operations'
import { dashboardQueryOptions } from '@/features/overview/queries'
import {
  vmQueryOptions,
  vmsListQueryOptions,
  useSlotAccount,
} from '@/features/vm/queries'
import { vmConfirmClass } from '@/features/vm/vm-confirm-dialog'
import { useVmWrite } from './use-vm-write'
import { VmDialog } from './vm-dialog'
import { VmDialogActions } from './vm-dialog-actions'

const PRESETS: ReadonlyArray<[string, number]> = [
  ['+7 天', 7],
  ['+30 天', 30],
  ['+1 年', 365],
]

function ClearManualExpiry({
  account,
  vm,
  isPending,
  onClear,
  error,
  onReset,
  inputRef,
  returnFocusRef,
}: {
  account: string
  vm: Vm
  isPending: boolean
  onClear: () => void
  error?: string
  onReset: () => void
  inputRef: RefObject<HTMLInputElement | null>
  returnFocusRef?: RefObject<HTMLElement | null>
}) {
  const manualDate =
    vm.subscription_expires_source === 'manual'
      ? vm.subscription_expires_at
      : null
  const [target, setTarget] = useState<{
    date: string
    account: string
  } | null>(null)
  const clearBtnRef = useRef<HTMLButtonElement>(null)
  const stale =
    target !== null &&
    (target.date !== manualDate || target.account !== account)
  useEffect(() => {
    if (!stale || isPending) return
    setTarget(null)
    toast.warning('账号或手工日期已变更，清除确认已取消，请重新核对。')
  }, [stale, isPending])
  return (
    <>
      {manualDate && (
        <Button
          ref={clearBtnRef}
          variant='destructive-outline'
          size='sm'
          disabled={isPending}
          onClick={() => {
            onReset()
            setTarget({ date: manualDate, account })
          }}
        >
          清除手工日期
        </Button>
      )}
      <ConfirmDialog
        open={target !== null && (!stale || isPending)}
        onOpenChange={(next) => !next && setTarget(null)}
        className={vm.gemini ? undefined : vmConfirmClass}
        title='清除手工日期？'
        desc={`清除 ${vm.name || vm.id} 的手工日期 ${target?.date ?? ''} 并恢复自动读取。`}
        confirmText='确认清除'
        destructive
        isLoading={isPending}
        disabled={stale}
        returnFocusRef={{
          get current() {
            return (
              clearBtnRef.current ??
              inputRef.current ??
              returnFocusRef?.current ??
              null
            )
          },
        }}
        handleConfirm={() => {
          if (target && !stale && !isPending) onClear()
        }}
      >
        {error ? (
          <p role='alert' className='text-sm text-destructive'>
            {error}
          </p>
        ) : null}
      </ConfirmDialog>
    </>
  )
}

export function SubscriptionExpiryDialog({
  vm,
  beginWrite,
  preserveDraft = false,
  open,
  onOpenChange,
  returnFocusRef,
}: {
  vm: Vm | null
  preserveDraft?: boolean
  beginWrite?: BeginGeminiWrite
  open: boolean
  onOpenChange: (open: boolean) => void
  returnFocusRef?: RefObject<HTMLElement | null>
}) {
  const qc = useQueryClient()
  const inputRef = useRef<HTMLInputElement>(null)
  const retain = Boolean(vm?.gemini || preserveDraft)
  const identity = vm?.id
  const account = useSlotAccount(vm).key
  const [draft, setDraft] = useState<{
    id: string
    account: string
    date: string
    manualAtStart: boolean
    expired?: boolean
  } | null>(null)
  const accountChanged =
    !!draft &&
    draft.id === identity &&
    (draft.expired || draft.account !== account)

  useEffect(() => {
    if (!retain && !open) setDraft(null)
    else if (accountChanged && !draft.expired)
      setDraft({ ...draft, expired: true })
  }, [open, retain, accountChanged, draft])
  const submitting = useRef(false)
  const hasManual = vm?.subscription_expires_source === 'manual'
  const removed =
    retain &&
    !accountChanged &&
    draft &&
    draft.id === identity &&
    draft.manualAtStart &&
    !hasManual
  const { mutate, isPending, error, reset } = useVmWrite(
    preserveDraft && !vm?.gemini ? vm?.id : undefined,
    (value: string | null) => (value ? '保存订阅到期日期' : '清除手工到期日期'),
    trackedGeminiMutationOptions(beginWrite, {
      write: (value: string | null) => {
        if (!vm?.gemini) return
        if (value === null) return '清除手工订阅到期日期'
        return removed ? '重新设置订阅到期日期' : '保存订阅到期日期'
      },
      mutationFn: async (nextValue: string | null) => {
        if (!vm) throw new Error('missing slot')
        if (vm.gemini) {
          const updated = await api<GeminiEnvironmentMutationResponse>(
            geminiResource(vm.id),
            {
              method: 'PATCH',
              body: JSON.stringify({ subscription_expires_at: nextValue }),
            }
          )
          return { kind: 'gemini' as const, updated }
        }
        const receipt = await api<{ vm?: Vm; vm_id?: string; id?: string }>(
          `/api/panel/vms/${encodeURIComponent(vm.id)}`,
          {
            method: 'PATCH',
            body: JSON.stringify({ subscription_expires_at: nextValue }),
          }
        )
        return { ...receipt, kind: 'vm' as const }
      },
      onSuccess: async (res) => {
        if (!vm) return
        if (res.kind === 'gemini') {
          const env = unwrapGeminiEnvironment(res.updated)
          if (env) {
            await syncGeminiEnvironment(qc, env)
          } else {
            await qc.invalidateQueries({ queryKey: GEMINI_INVENTORY_KEY })
          }
          return
        }
        await Promise.all([
          qc.invalidateQueries({ queryKey: vmsListQueryOptions().queryKey }),
          qc.invalidateQueries({ queryKey: vmQueryOptions(vm.id).queryKey }),
          qc.invalidateQueries({ queryKey: dashboardQueryOptions().queryKey }),
        ])
      },
      onSettled: () => {
        submitting.current = false
      },
    })
  )

  if (!vm) return null

  function saveExpiry(value: string | null) {
    // 同一事件循环内按钮尚未禁用，保存与清除共用同步锁。
    if (submitting.current || isPending || (value && accountChanged)) return
    submitting.current = true
    mutate(value, {
      // 逐次回调只在原弹窗仍挂载时运行，卸载后的反馈由写请求上下文负责。
      onSuccess: () => {
        setDraft(null)
        toast.success(value ? '已保存订阅到期时间' : '已清除手工订阅到期时间')
        onOpenChange(false)
      },
      onError: (err) => {
        if (value) toast.error(err.message || '保存订阅到期时间失败')
      },
    })
  }
  const date =
    draft && draft.id === identity && !accountChanged
      ? draft.date
      : subscriptionDateInputValue(vm)
  const changeDate = (value: string) =>
    setDraft(
      value === subscriptionDateInputValue(vm)
        ? null
        : {
            id: vm.id,
            account,
            date: value,
            manualAtStart:
              draft?.id === vm.id && !accountChanged
                ? draft.manualAtStart
                : hasManual,
          }
    )
  const trimmedDate = date.trim()
  const oauthUntil =
    isCodexVm(vm) && !vm.gemini ? vm.chatgpt_subscription_active_until : null

  const applyPreset = (days: number) => {
    const today = formatLocalCalendarDate(new Date())
    const anchor = trimmedDate && trimmedDate > today ? trimmedDate : today
    changeDate(shiftCalendarDate(anchor, days))
  }

  return (
    <VmDialog
      vm={vm}
      title='设置订阅到期时间'
      returnFocusRef={returnFocusRef}
      open={open}
      onOpenChange={(next) => !submitting.current && onOpenChange(next)}
    >
      <div className='grid gap-3 py-1'>
        {accountChanged && (
          <p role='alert' className='text-sm text-destructive'>
            账号已更换，原草稿已失效。请核对当前账号并重新选择日期。
          </p>
        )}
        {removed ? (
          <p role='alert' className='text-sm text-destructive'>
            手工日期已被清除。下方保留本地草稿，保存将重新设置到期日期。
          </p>
        ) : null}
        <div className='grid gap-1.5'>
          <Label htmlFor='vm-subscription-expiry-date'>到期日期</Label>
          <Input
            ref={inputRef}
            id='vm-subscription-expiry-date'
            type='date'
            min='2000-01-01'
            max='2100-12-31'
            value={date}
            onChange={(e) => changeDate(e.target.value)}
            disabled={isPending}
          />
        </div>
        <div className='flex flex-wrap items-center gap-1.5'>
          <span className='text-xs text-muted-foreground'>快捷延长：</span>
          {PRESETS.map(([label, days]) => (
            <Button
              key={days}
              type='button'
              size='sm'
              variant='outline'
              className='h-7 px-2 text-xs'
              disabled={isPending}
              onClick={() => applyPreset(days)}
            >
              {label}
            </Button>
          ))}
        </div>
        {oauthUntil ? (
          <p className='text-xs text-muted-foreground'>
            凭证自动读取（OAuth id_token）：{fmtExpiresAt(oauthUntil)}
            。手工设置会优先展示；清除后恢复自动读取。
          </p>
        ) : (
          <p className='text-xs text-muted-foreground'>
            按本地日历当天结束（23:59）计；更换或重置账号后会自动失效，不会串用到新账号。
          </p>
        )}
      </div>
      <VmDialogActions pending={isPending}>
        {open && (
          <ClearManualExpiry
            key={identity}
            account={account}
            vm={vm}
            inputRef={inputRef}
            returnFocusRef={returnFocusRef}
            isPending={isPending}
            error={error?.message}
            onReset={reset}
            onClear={() => saveExpiry(null)}
          />
        )}
        {retain && draft?.id === vm.id && (
          <Button
            variant='outline'
            size='sm'
            disabled={isPending}
            onClick={() => {
              setDraft(null)
              onOpenChange(false)
            }}
          >
            放弃修改
          </Button>
        )}
        <Button
          size='sm'
          disabled={
            accountChanged ||
            !trimmedDate ||
            trimmedDate < '2000-01-01' ||
            trimmedDate > '2100-12-31'
          }
          loading={isPending}
          onClick={() => saveExpiry(trimmedDate)}
        >
          {removed ? '重新设置到期日期' : '保存'}
        </Button>
      </VmDialogActions>
    </VmDialog>
  )
}
