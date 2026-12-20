import { useEffect, useRef, useState } from 'react'
import { useMutation, useQueryClient } from '@tanstack/react-query'
import type { ActiveUsageQueryResult, Vm } from '@/types/panel-vm'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { dashboardQueryOptions } from '@/features/overview/queries'
import {
  conflictStillDivergent,
  describeActiveUsageOutcome,
} from './active-usage-model'
import {
  vmQueryOptions,
  vmsListQueryOptions,
  slotAccount,
  receiptId,
} from './queries'

export function useActiveUsage(vm: Vm, refreshAll?: () => Promise<void>) {
  const qc = useQueryClient()
  const account = JSON.stringify(slotAccount(vm))
  const [conflict, setConflict] = useState<{
    account: string
    result: ActiveUsageQueryResult
  } | null>(null)
  const [confirmation, setConfirmation] =
    useState<ActiveUsageQueryResult | null>(null)
  const current = useRef<string | null>(account)
  useEffect(() => {
    current.current = account
    setConflict(null)
    setConfirmation(null)
    return () => {
      current.current = null
    }
  }, [account])
  const mutationKey = ['active-usage', vm.id]
  const query = useMutation({
    mutationKey,
    meta: { vmWrite: refreshAll ? true : vm.id },
    onMutate: () => account,
    mutationFn: (opts?: { forceReconcile?: boolean }) =>
      api<ActiveUsageQueryResult>(
        `/api/panel/vms/${encodeURIComponent(vm.id)}/usage/query`,
        {
          method: 'POST',
          ...(opts?.forceReconcile
            ? { body: JSON.stringify({ force_reconcile: true }) }
            : {}),
          signal: AbortSignal.timeout(75_000),
        }
      ),
    onSuccess: async (data, variables, origin = account) => {
      const forced = Boolean(variables?.forceReconcile)
      if (refreshAll) await refreshAll()
      else
        await Promise.all([
          qc.invalidateQueries({ queryKey: vmQueryOptions(vm.id).queryKey }),
          qc.invalidateQueries({ queryKey: vmsListQueryOptions().queryKey }),
          qc.invalidateQueries({ queryKey: dashboardQueryOptions().queryKey }),
        ])
      const outcome = describeActiveUsageOutcome(data, forced)
      const level = outcome.kind === 'reconciled' ? 'success' : 'warning'
      if (current.current !== origin) {
        toast[level](
          `${receiptId(data, vm.id)} · ${forced ? '按官方校准' : '主动查询'}，${outcome.message}`
        )
        return
      }
      setConfirmation(null)
      setConflict(
        outcome.canForceReconcile ? { account: origin, result: data } : null
      )
      if (outcome.canForceReconcile && data) {
        toast.warning(outcome.message, {
          action: { label: '按官方校准', onClick: () => setConfirmation(data) },
        })
      } else toast[level](outcome.message)
    },
    onError: (error: Error, variables) =>
      toast.error(
        `${receiptId((error as { data?: unknown }).data, vm.id)} · ${variables?.forceReconcile ? '按官方校准' : '主动查询'}失败，${error.message}`
      ),
  })
  const result = conflict?.account === account ? conflict.result : null
  const activeOutcome = result ? describeActiveUsageOutcome(result) : null
  const retainedWindows = activeOutcome?.retainedWindows ?? []
  const canForceReconcile = Boolean(
    activeOutcome?.canForceReconcile &&
    conflictStillDivergent(vm, retainedWindows)
  )
  const confirmOpen = canForceReconcile && confirmation === result
  const submit = (force = false) => {
    if (force && !confirmOpen) return
    if (qc.isMutating({ mutationKey })) {
      toast.info('正在查询额度，请稍后重试。')
      return
    }
    query.mutate(force ? { forceReconcile: true } : undefined)
  }
  return {
    query,
    activeOutcome,
    retainedWindows,
    canForceReconcile,
    confirmOpen,
    submit,
    setConfirmOpen: (open: boolean) => setConfirmation(open ? result : null),
  }
}
