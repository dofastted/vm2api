import { useState, useEffect, useRef } from 'react'
import { useMutation, useQueryClient } from '@tanstack/react-query'
import type { Vm } from '@/types/panel-vm'
import { RefreshCw, RotateCcw } from 'lucide-react'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { cn } from '@/lib/utils'
import { Button } from '@/components/ui/button'
import { dashboardQueryOptions } from '@/features/overview/queries'
import {
  describeCodexCredits,
  formatOpenaiQuotaRefreshToast,
  type CodexCreditsStatusKey,
  type OpenaiQuotaPayload,
} from '@/features/vm/openai-credits'
import {
  receiptId,
  useSlotAccount,
  vmQueryOptions,
  vmsListQueryOptions,
} from '@/features/vm/queries'
import { useVmPerms } from '@/features/vm/vm-perms'
import { VmConfirmDialog } from './vm-confirm-dialog'
import { VmDialogPending } from './vm-dialog-actions'

function creditStatusTone(statusKey: CodexCreditsStatusKey): string {
  switch (statusKey) {
    case 'spendable':
      return 'text-[color:var(--status-ok)]'
    case 'stale':
      return 'text-[color:var(--status-warn)]'
    case 'rate_limited':
      return 'text-[color:var(--status-bad)]'
    default:
      return 'text-muted-foreground'
  }
}

export function useOpenaiQuotaActions(vm: Vm) {
  const qc = useQueryClient()
  const resetCredits = vm.reset_credits
  const available = Math.max(0, Number(resetCredits?.available_count) || 0)
  const expiry = resetCredits?.credits?.[0]?.expires_at

  const refreshAll = async () => {
    await Promise.all([
      qc.invalidateQueries({ queryKey: vmQueryOptions(vm.id).queryKey }),
      qc.invalidateQueries({ queryKey: vmsListQueryOptions().queryKey }),
      qc.invalidateQueries({ queryKey: dashboardQueryOptions().queryKey }),
    ])
  }

  const submitting = useRef(false)
  const mounted = useRef(true)
  useEffect(() => {
    mounted.current = true
    return () => {
      mounted.current = false
    }
  }, [])
  const refresh = useMutation({
    onSettled: () => {
      submitting.current = false
    },
    meta: { vmWrite: vm.id },
    mutationFn: () =>
      api<OpenaiQuotaPayload>(
        `/api/panel/vms/${encodeURIComponent(vm.id)}/openai-quota/refresh`,
        { method: 'POST' }
      ),
    onSuccess: async (data) => {
      await refreshAll()
      const message = formatOpenaiQuotaRefreshToast(data)
      const target = receiptId(data, mounted.current ? '' : vm.id)
      toast.success(target ? `${target} · ${message}` : message)
    },
    onError: (error: Error & { data?: unknown }) =>
      toast.error(
        `${receiptId(error.data, vm.id)} 刷新额度失败：${error.message}`
      ),
  })

  const reset = useMutation({
    meta: { vmWrite: vm.id },
    mutationFn: () =>
      api<OpenaiQuotaPayload>(
        `/api/panel/vms/${encodeURIComponent(vm.id)}/openai-quota/reset`,
        { method: 'POST', signal: AbortSignal.timeout(90_000) }
      ),
    onSuccess: async (data) => {
      setConfirm(false)
      await refreshAll()
      const target = receiptId(data, vm.id)
      if (data?.warning === 'reset_credit_cache_refresh_failed') {
        toast.warning(`${target} 重置券已消费，但回读额度失败，请再点刷新`)
        return
      }
      toast.success(`${target} 已使用一张重置券`)
    },
    onSettled: () => {
      submitting.current = false
    },
    onError: (error: Error & { data?: unknown }) =>
      toast.error(
        `${receiptId(error.data, vm.id)} 使用重置券失败：${error.message}`
      ),
  })

  const submit = (mutation: typeof refresh) => () => {
    if (submitting.current || mutation.isPending) return
    submitting.current = true
    mutation.mutate()
  }
  const queryQuota = { ...refresh, mutate: submit(refresh) }
  const resetQuota = { ...reset, mutate: submit(reset) }
  const version = JSON.stringify([useSlotAccount(vm).key, resetCredits])
  const [target, setTarget] = useState<string | null>(null)
  const confirm =
    target !== null && (target === version || resetQuota.isPending)
  const setConfirm = (open: boolean) => setTarget(open ? version : null)
  useEffect(() => {
    if (target && !confirm) {
      setTarget(null)
      toast.warning('重置券已变化，请重新确认。')
    }
  }, [target, confirm])
  return {
    available,
    confirm,
    resetCredits,
    expiry,
    queryQuota,
    resetQuota,
    setConfirm,
    busy: queryQuota.isPending || resetQuota.isPending,
  }
}

export function CodexQuotaRetry({ vm }: { vm: Vm }) {
  const { busy, queryQuota } = useOpenaiQuotaActions(vm)
  const canUse = useVmPerms().credential
  if (!canUse) return null
  return (
    <Button
      type='button'
      size='sm'
      variant='outline'
      disabled={busy}
      onClick={() => queryQuota.mutate()}
    >
      <RefreshCw className={cn('size-3', busy && 'animate-spin')} />
      {busy ? '刷新中' : '刷新额度'}
    </Button>
  )
}

export function OpenaiQuotaActions({
  vm,
  compact = false,
  now = Date.now(),
}: {
  vm: Vm
  compact?: boolean
  now?: number
}) {
  const {
    available,
    busy,
    confirm,
    resetCredits,
    queryQuota,
    resetQuota,
    setConfirm,
  } = useOpenaiQuotaActions(vm)
  const canUse = useVmPerms().credential
  const creditView = describeCodexCredits(vm, now)
  const hasSnapshot =
    vm.codex_credits != null ||
    resetCredits != null ||
    creditView.statusKey === 'rate_limited'

  if (!canUse && !hasSnapshot) return null

  return (
    <div
      className={cn('grid gap-1', !compact && 'gap-1.5')}
      data-row-actions
      onClick={(event) => event.stopPropagation()}
      onKeyDown={(event) => event.stopPropagation()}
    >
      <VmDialogPending pending={busy} />
      {hasSnapshot ? (
        <div className='flex flex-wrap items-center gap-x-2 gap-y-0.5 text-[11px] text-muted-foreground'>
          <span>
            Codex 积分{' '}
            <b className='font-mono font-semibold text-foreground tabular-nums'>
              {creditView.balanceText}
            </b>
          </span>
          <span
            className={cn(
              'font-medium',
              creditStatusTone(creditView.statusKey)
            )}
            title={
              creditView.fetchedAtMs != null
                ? `查询时间 ${new Date(creditView.fetchedAtMs).toLocaleString()}`
                : undefined
            }
          >
            {creditView.statusText}
            {creditView.agoText ? `（${creditView.agoText}）` : ''}
          </span>
          <span className='tabular-nums'>
            重置券{' '}
            {resetCredits?.available_count != null
              ? `${available} 张`
              : '未查询'}
          </span>
        </div>
      ) : null}
      {canUse ? (
        <div
          className={cn(
            'flex flex-wrap items-center gap-1',
            !compact && 'gap-2'
          )}
        >
          <Button
            size='sm'
            variant={compact ? 'ghost' : 'outline'}
            disabled={busy}
            title='刷新上游套餐额度、Codex 积分与重置券'
            className={
              compact
                ? 'h-6 gap-1 px-1.5 text-[11px] text-muted-foreground'
                : undefined
            }
            onClick={() => queryQuota.mutate()}
          >
            <RefreshCw
              className={cn('size-3', queryQuota.isPending && 'animate-spin')}
            />
            {queryQuota.isPending ? '刷新中' : '刷新额度和积分'}
          </Button>
          <Button
            size='sm'
            variant='destructive-outline'
            disabled={busy || available < 1}
            title={
              available < 1
                ? resetCredits
                  ? '可用重置券 0 张'
                  : '先刷新查询重置券张数'
                : `消费 1 / ${available} 张上游重置券`
            }
            className={
              compact
                ? 'h-6 gap-1 px-1.5 text-[11px] text-muted-foreground disabled:text-muted-foreground/50'
                : undefined
            }
            onClick={() => {
              resetQuota.reset()
              setConfirm(true)
            }}
          >
            <RotateCcw
              className={cn('size-3', resetQuota.isPending && 'animate-spin')}
            />
            {resetQuota.isPending ? '使用中' : '使用重置券'}
          </Button>
          <VmConfirmDialog
            vm={vm}
            error={resetQuota.error}

            open={confirm && canUse}
            onOpenChange={setConfirm}
            title={`使用一张重置券`}
            desc={`将消费 1 / ${available} 张上游重置券，不可退回。`}
            confirmText='确认使用'
            destructive
            isLoading={resetQuota.isPending}
            disabled={!available || !canUse}
            handleConfirm={() => {
              if (confirm && available && canUse) resetQuota.mutate()
            }}
          />
        </div>
      ) : null}
    </div>
  )
}
