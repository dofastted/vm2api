import { lazy, Suspense, useCallback, useMemo, useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import type { UsageAccountRow } from '@/types/panel-usage'
import type { Vm } from '@/types/panel-vm'
import { BarChart3 } from 'lucide-react'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { slotCodeOf, slotDisplayTitle } from '@/lib/vm-kind'
import { poolStatus } from '@/lib/vm-status'
import { Button } from '@/components/ui/button'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { PlatformChip } from '@/components/platform-chip'
import { StatusMark } from '@/components/status-mark'
import { SupplierTagDialog } from '@/features/afo/supplier-tag-dialog'
import { meQueryOptions } from '@/features/auth/queries'
import {
  GeminiEnvironments,
  type GeminiEnvironment,
} from '@/features/import/gemini-environments'
import {
  GEMINI_INVENTORY_KEY,
  enableGeminiEnvironment,
  fetchGeminiCredentialJson,
  geminiResource,
  syncGeminiEnvironment,
  triggerGeminiCredentialJsonDownload,
  unwrapGeminiEnvironment,
} from '@/features/import/gemini-operations'
import { dashboardQueryOptions } from '@/features/overview/queries'
import { clearVmRestriction } from '@/features/vm/clear-restriction'
import { vmQueryOptions, vmsListQueryOptions } from '@/features/vm/queries'
import {
  SchedulableSwitch,
  vmSchedulableProps,
} from '@/features/vm/schedulable-switch'
import { SubscriptionExpiryDialog } from '@/features/vm/subscription-expiry-dialog'
import {
  VmActionsContext,
  type VmActions,
} from '@/features/vm/vm-actions-context'
import { VmAssignOwnerDialog } from '@/features/vm/vm-assign-owner-dialog'
import { VmDetailCard } from '@/features/vm/vm-detail-card'
import { canReclaimVm, patchVmOwner } from '@/features/vm/vm-owner'
import { VmSeats } from '@/features/vm/vm-rack-blade'
import { VmReauthDialog } from '@/features/vm/vm-reauth-dialog'
import { VmRecoveryDialog } from '@/features/vm/vm-recovery-dialog'
import { VmTestDialog } from '@/features/vm/vm-test-dialog'

// 统计弹窗带 recharts（约 100 KB gzip），只在点开时加载，不拖慢虚拟机列表和密钥页首屏。
const VmStatsDialog = lazy(() =>
  import('@/features/vm/vm-stats-dialog').then((m) => ({
    default: m.VmStatsDialog,
  }))
)

/**
 * 持有详情卡与测试 / 统计 / 重新授权 / 恢复服务弹窗的开关，行与卡片只发「打开哪台」。
 * 弹窗内的 Vm 始终从列表缓存里按 id 取，轮询刷新后卡面数据同步更新。
 */
export function VmActionsProvider({
  slots,
  accounts,
  onReset,
  onDelete,
  children,
}: {
  slots?: Vm[]
  accounts?: UsageAccountRow[]
  onReset?: (vm: Vm) => void
  onDelete?: (vm: Vm) => void
  children: React.ReactNode
}) {
  const qc = useQueryClient()
  const me = useQuery(meQueryOptions())
  const isAdmin = me.data?.role === 'admin'
  const hasExternalSlots = slots !== undefined
  const list = useQuery({
    ...vmsListQueryOptions(),
    enabled: !hasExternalSlots,
    subscribed: !hasExternalSlots,
  })
  const [detailId, setDetailId] = useState<string | null>(null)
  const [geminiTarget, setGeminiTarget] = useState<{
    vm: Vm
    tab: 'account' | 'proxy' | 'test'
    reauthOpen?: boolean
  } | null>(null)
  const [testId, setTestId] = useState<string | null>(null)
  const [statsId, setStatsId] = useState<string | null>(null)
  // 首次打开后保持挂载，关闭动画照常播放。
  const [statsOpened, setStatsOpened] = useState(false)
  if (statsId != null && !statsOpened) setStatsOpened(true)
  const [reauthId, setReauthId] = useState<string | null>(null)
  const [recoveryId, setRecoveryId] = useState<string | null>(null)
  const [assignId, setAssignId] = useState<string | null>(null)
  const [supplierTagId, setSupplierTagId] = useState<string | null>(null)
  const [subExpiryId, setSubExpiryId] = useState<string | null>(null)
  const [reclaimTarget, setReclaimTarget] = useState<Vm | null>(null)
  const [recoverTarget, setRecoverTarget] = useState<Vm | null>(null)
  const items = hasExternalSlots ? slots : list.data?.items
  const byId = (id: string | null) =>
    (id && items?.find((vm) => vm.id === id)) || null

  const invalidate = (vm: Vm) =>
    Promise.all([
      qc.invalidateQueries({ queryKey: vmsListQueryOptions().queryKey }),
      qc.invalidateQueries({ queryKey: vmQueryOptions(vm.id).queryKey }),
      qc.invalidateQueries({ queryKey: dashboardQueryOptions().queryKey }),
      ...(vm.gemini
        ? [qc.invalidateQueries({ queryKey: GEMINI_INVENTORY_KEY })]
        : []),
    ])

  const {
    mutate: refreshToken,
    isPending: refreshPending,
    variables: refreshVars,
  } = useMutation({
    mutationFn: (vm: Vm) =>
      vm.gemini
        ? api<GeminiEnvironment>(`${geminiResource(vm.id)}/refresh`, {
            method: 'POST',
          })
        : api(`/api/panel/vms/${encodeURIComponent(vm.id)}/oauth/refresh`, {
            method: 'POST',
            body: JSON.stringify({}),
          }),
    onSuccess: async (data, vm) => {
      if (vm.gemini) {
        if (data && typeof data === 'object' && 'id' in data) {
          await syncGeminiEnvironment(qc, data as GeminiEnvironment)
        } else {
          await qc.invalidateQueries({ queryKey: GEMINI_INVENTORY_KEY })
        }
        toast.success(`已刷新 Gemini 数据 ${vm.name || vm.id}`)
        return
      }
      toast.success(`已刷新令牌 ${vm.id}`)
      await invalidate(vm)
    },
    onError: (error: Error) => toast.error(error.message),
  })
  const {
    mutate: pullModels,
    isPending: pullModelsPending,
    variables: pullModelsVars,
  } = useMutation({
    mutationFn: (vm: Vm) =>
      api<GeminiEnvironment>(`${geminiResource(vm.id)}/models`, {
        method: 'POST',
      }),
    onSuccess: async (data, vm) => {
      await syncGeminiEnvironment(qc, data)
      toast.success(`已拉取模型 ${vm.name || vm.id}`)
    },
    onError: (error: Error) => toast.error(error.message),
  })
  const {
    mutate: downloadGeminiJson,
    isPending: downloadJsonPending,
    variables: downloadJsonVars,
  } = useMutation({
    mutationFn: async (vm: Vm) => {
      const payload = await fetchGeminiCredentialJson(vm.id)
      const filename = triggerGeminiCredentialJsonDownload(payload, vm.id)
      return { payload, filename }
    },
    onSuccess: ({ payload, filename }) => {
      toast.success(
        payload.has_refresh_token
          ? `已下载原始 JSON（含 RT）：${filename}`
          : `已下载原始 JSON（不含 RT）：${filename}`
      )
    },
    onError: (error: Error) =>
      toast.error(error.message || '下载原始 JSON 失败'),
  })
  const {
    mutate: disableGemini,
    isPending: disablePending,
    variables: disableVars,
  } = useMutation({
    mutationFn: (vm: Vm) =>
      api(`${geminiResource(vm.id)}/disable`, { method: 'POST' }),
    onSuccess: async (_data, vm) => {
      await qc.invalidateQueries({ queryKey: GEMINI_INVENTORY_KEY })
      toast.success(`已停用 ${vm.name || vm.id}`)
    },
    onError: (error: Error) => toast.error(error.message),
  })
  const {
    mutate: enableGemini,
    isPending: enablePending,
    variables: enableVars,
  } = useMutation({
    mutationFn: (vm: Vm) => enableGeminiEnvironment(vm.id),
    onSuccess: async (data, vm) => {
      const updated = unwrapGeminiEnvironment(data)
      if (updated) {
        await syncGeminiEnvironment(qc, updated)
      } else {
        await qc.invalidateQueries({ queryKey: GEMINI_INVENTORY_KEY })
      }
      await invalidate(vm)
      toast.success(`已启用 ${vm.name || vm.id}`)
    },
    onError: (error: Error) => toast.error(error.message),
  })
  const {
    mutate: recoverState,
    isPending: recoverPending,
    variables: recoverVars,
  } = useMutation({
    mutationFn: (vm: Vm) => clearVmRestriction(vm),
    onSuccess: async (_data, vm) => {
      toast.success('已清除冷却 / 熔断并刷新状态')
      setRecoverTarget(null)
      await invalidate(vm)
    },
    onError: (error: Error) => toast.error(error.message),
  })
  const {
    mutate: activateVm,
    isPending: activatePending,
    variables: activateVars,
  } = useMutation({
    mutationFn: (vm: Vm) =>
      api(`/api/panel/vms/${encodeURIComponent(vm.id)}/activate`, {
        method: 'POST',
      }),
    onSuccess: async (_data, vm) => {
      toast.success(`已设为活跃槽 ${vm.id}`)
      await invalidate(vm)
    },
    onError: (error: Error) => toast.error(error.message),
  })
  const {
    mutate: deactivateVm,
    isPending: deactivatePending,
    variables: deactivateVars,
  } = useMutation({
    mutationFn: (vm: Vm) =>
      api(`/api/panel/vms/${encodeURIComponent(vm.id)}/deactivate`, {
        method: 'POST',
      }),
    onSuccess: async (_data, vm) => {
      toast.success(`已取消活跃槽 ${vm.id}`)
      await invalidate(vm)
    },
    onError: (error: Error) => toast.error(error.message),
  })
  const {
    mutate: setOwner,
    isPending: ownerPending,
    variables: ownerVars,
  } = useMutation({
    mutationFn: ({ vm, user_id }: { vm: Vm; user_id: string | null }) =>
      patchVmOwner(vm.id, user_id, Boolean(vm.gemini)),
    onSuccess: async (_data, { vm, user_id }) => {
      toast.success(user_id ? '已分配给租户' : '已收回进平台池')
      setAssignId(null)
      setReclaimTarget(null)
      await invalidate(vm)
    },
    onError: (error: Error) => toast.error(error.message),
  })

  const ownerBusyId = ownerPending ? (ownerVars?.vm.id ?? null) : null
  const refreshingId = refreshPending ? (refreshVars?.id ?? null) : null
  const pullingModelsId = pullModelsPending
    ? (pullModelsVars?.id ?? null)
    : null
  const downloadingJsonId = downloadJsonPending
    ? (downloadJsonVars?.id ?? null)
    : null
  const disablingId = disablePending ? (disableVars?.id ?? null) : null
  const enablingId = enablePending ? (enableVars?.id ?? null) : null
  const recoveringId = recoverPending ? (recoverVars?.id ?? null) : null
  const activatingId = activatePending
    ? (activateVars?.id ?? null)
    : deactivatePending
      ? (deactivateVars?.id ?? null)
      : null

  const openDetail = useCallback((vm: Vm) => {
    if (vm.gemini) setGeminiTarget({ vm, tab: 'account' })
    else setDetailId(vm.id)
  }, [])
  const openTest = useCallback((vm: Vm) => {
    if (vm.gemini) setGeminiTarget({ vm, tab: 'test' })
    else setTestId(vm.id)
  }, [])
  const openProxy = useCallback((vm: Vm) => {
    if (vm.gemini) setGeminiTarget({ vm, tab: 'proxy' })
  }, [])
  const openStats = useCallback((vm: Vm) => setStatsId(vm.id), [])
  const openReauth = useCallback((vm: Vm) => {
    if (vm.gemini) setGeminiTarget({ vm, tab: 'account', reauthOpen: true })
    else setReauthId(vm.id)
  }, [])
  const openRecovery = useCallback((vm: Vm) => setRecoveryId(vm.id), [])
  const requestRecover = useCallback((vm: Vm) => setRecoverTarget(vm), [])
  const openAssignOwner = useCallback((vm: Vm) => setAssignId(vm.id), [])
  const reclaimOwner = useCallback((vm: Vm) => setReclaimTarget(vm), [])
  const openSupplierTag = useCallback((vm: Vm) => setSupplierTagId(vm.id), [])
  const openSubscriptionExpiry = useCallback(
    (vm: Vm) => setSubExpiryId(vm.id),
    []
  )

  const actions = useMemo<VmActions>(
    () => ({
      openDetail,
      openTest,
      openProxy,
      openStats,
      openReauth,
      openRecovery,
      refreshToken,
      pullModels,
      ...(isAdmin ? { downloadGeminiJson } : {}),
      disableGemini,
      enableGemini,
      recover: requestRecover,
      refreshingId,
      pullingModelsId,
      downloadingJsonId,
      disablingId,
      enablingId,
      recoveringId,
      reset: onReset,
      remove: onDelete,
      activate: activateVm,
      deactivate: deactivateVm,
      activatingId,
      ...(isAdmin
        ? {
            openAssignOwner,
            reclaimOwner,
            openSupplierTag,
            openSubscriptionExpiry,
            ownerBusyId,
          }
        : {}),
    }),
    [
      openDetail,
      openTest,
      openProxy,
      openStats,
      openReauth,
      openRecovery,
      refreshToken,
      pullModels,
      downloadGeminiJson,
      disableGemini,
      enableGemini,
      requestRecover,
      refreshingId,
      pullingModelsId,
      downloadingJsonId,
      disablingId,
      enablingId,
      recoveringId,
      onReset,
      onDelete,
      activateVm,
      deactivateVm,
      activatingId,
      isAdmin,
      openAssignOwner,
      reclaimOwner,
      openSupplierTag,
      openSubscriptionExpiry,
      ownerBusyId,
    ]
  )

  const liveGeminiTarget = geminiTarget
    ? (byId(geminiTarget.vm.id) ?? geminiTarget.vm)
    : null

  return (
    <VmActionsContext.Provider value={actions}>
      {children}
      {isAdmin && geminiTarget && liveGeminiTarget ? (
        <Dialog open onOpenChange={(open) => !open && setGeminiTarget(null)}>
          <DialogContent className='max-h-[85dvh] overflow-y-auto sm:max-w-2xl'>
            <DialogHeader className='space-y-2'>
              <div className='flex flex-wrap items-center gap-2 pr-8'>
                <PlatformChip kind='gemini' />
                {slotCodeOf(liveGeminiTarget) ? (
                  <span className='rounded border border-border/70 bg-muted/60 px-1.5 py-0.5 font-mono text-xs font-medium text-muted-foreground tabular-nums'>
                    {slotCodeOf(liveGeminiTarget)}
                  </span>
                ) : null}
                <DialogTitle className='truncate'>
                  {slotDisplayTitle(liveGeminiTarget)}
                </DialogTitle>
                <StatusMark
                  variant='pill'
                  tone={poolStatus(liveGeminiTarget)}
                />
                <div className='ms-auto flex items-center gap-2'>
                  <VmSeats vm={liveGeminiTarget} compact />
                  <SchedulableSwitch
                    {...vmSchedulableProps(liveGeminiTarget)}
                  />
                  <Button
                    type='button'
                    size='sm'
                    variant='outline'
                    className='h-7 gap-1 px-2 text-xs'
                    onClick={() => setStatsId(liveGeminiTarget.id)}
                  >
                    <BarChart3 className='size-3.5' />
                    查看统计
                  </Button>
                </div>
              </div>
              <DialogDescription>
                Gemini 宿主环境
                {slotCodeOf(liveGeminiTarget)
                  ? ` · ${slotCodeOf(liveGeminiTarget)}`
                  : ''}
                {' · '}
                {liveGeminiTarget.id}
              </DialogDescription>
            </DialogHeader>
            <GeminiEnvironments
              key={`${liveGeminiTarget.id}:${geminiTarget.tab}:${geminiTarget.reauthOpen ? 'reauth' : 'view'}`}
              environmentId={liveGeminiTarget.id}
              initialTab={geminiTarget.tab}
              initialReauthOpen={Boolean(geminiTarget.reauthOpen)}
            />
          </DialogContent>
        </Dialog>
      ) : null}
      <VmDetailCard
        vm={byId(detailId)}
        accounts={accounts}
        onOpenChange={(open) => !open && setDetailId(null)}
      />
      <VmTestDialog
        vm={byId(testId)}
        onOpenChange={(open) => !open && setTestId(null)}
      />
      {statsOpened ? (
        <Suspense fallback={null}>
          <VmStatsDialog
            vm={byId(statsId)}
            accounts={accounts}
            onOpenChange={(open) => !open && setStatsId(null)}
          />
        </Suspense>
      ) : null}
      <VmReauthDialog
        vm={byId(reauthId)}
        onOpenChange={(open) => !open && setReauthId(null)}
      />
      <VmRecoveryDialog
        vm={byId(recoveryId)}
        open={recoveryId != null}
        onOpenChange={(open) => !open && setRecoveryId(null)}
      />
      <ConfirmDialog
        open={recoverTarget != null}
        onOpenChange={(open) => !open && setRecoverTarget(null)}
        title='清除冷却 / 熔断'
        desc={
          recoverTarget
            ? `将清除 ${recoverTarget.id} 当前冷却、熔断或限制并刷新状态，槽位将重新参与调度。`
            : ''
        }
        confirmText='确认清除'
        destructive
        isLoading={recoverPending}
        handleConfirm={() => recoverTarget && recoverState(recoverTarget)}
      />
      {isAdmin ? (
        <>
          <VmAssignOwnerDialog
            vm={byId(assignId)}
            open={assignId != null}
            pending={ownerPending && ownerVars?.user_id != null}
            onOpenChange={(open) => !open && setAssignId(null)}
            onConfirm={(userId) => {
              const vm = byId(assignId)
              if (vm) setOwner({ vm, user_id: userId })
            }}
          />
          <SupplierTagDialog
            vm={byId(supplierTagId)}
            open={supplierTagId != null}
            onOpenChange={(open) => !open && setSupplierTagId(null)}
          />
          <SubscriptionExpiryDialog
            vm={byId(subExpiryId)}
            open={subExpiryId != null}
            onOpenChange={(open) => !open && setSubExpiryId(null)}
          />
          <ConfirmDialog
            open={reclaimTarget != null}
            onOpenChange={(open) => !open && setReclaimTarget(null)}
            title='收回槽位'
            desc={
              reclaimTarget ? (
                <>
                  将把 <span className='font-mono'>{reclaimTarget.id}</span>{' '}
                  收回平台池，当前租户将不再看到该槽。自建 VM
                  不能收回，请使用删除。
                </>
              ) : (
                ''
              )
            }
            cancelBtnText='取消'
            confirmText='确认收回'
            destructive
            isLoading={ownerPending && ownerVars?.user_id === null}
            disabled={reclaimTarget != null && !canReclaimVm(reclaimTarget)}
            handleConfirm={() => {
              if (reclaimTarget && canReclaimVm(reclaimTarget)) {
                setOwner({ vm: reclaimTarget, user_id: null })
              }
            }}
          />
        </>
      ) : null}
    </VmActionsContext.Provider>
  )
}
