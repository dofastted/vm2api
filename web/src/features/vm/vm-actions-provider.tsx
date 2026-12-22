import { lazy, Suspense, useMemo, useRef, useState } from 'react'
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
import {
  capabilitiesFor,
  PanelCapabilitiesContext,
} from '@/features/auth/capabilities'
import { meQueryOptions } from '@/features/auth/queries'
import type { GeminiEnvironment } from '@/features/import/gemini-environments'
import {
  GEMINI_INVENTORY_KEY,
  enableGeminiEnvironment,
  fetchGeminiCredentialJson,
  geminiResource,
  probeGeminiEnvironmentUsage,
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
import {
  VmActionsContext,
  type VmActions,
} from '@/features/vm/vm-actions-context'
import { canReclaimVm, patchVmOwner } from '@/features/vm/vm-owner'
import { vmPermsFor } from '@/features/vm/vm-perms'
import { VmSeats } from '@/features/vm/vm-seats'
import { useCloseGuard } from '@/features/vm/vm-write-guard'

const GeminiEnvironments = lazy(() =>
  import('@/features/import/gemini-environments').then((m) => ({
    default: m.GeminiEnvironments,
  }))
)

// 统计弹窗带 recharts（约 100 KB gzip），只在点开时加载，不拖慢虚拟机列表和密钥页首屏。
const VmStatsDialog = lazy(() =>
  import('@/features/vm/vm-stats-dialog').then((m) => ({
    default: m.VmStatsDialog,
  }))
)

// 其余弹窗同理：首次打开时才下载，之后保持挂载以播放关闭动画。
const SupplierTagDialog = lazy(() =>
  import('@/features/afo/supplier-tag-dialog').then((m) => ({
    default: m.SupplierTagDialog,
  }))
)
const SubscriptionExpiryDialog = lazy(() =>
  import('@/features/vm/subscription-expiry-dialog').then((m) => ({
    default: m.SubscriptionExpiryDialog,
  }))
)
const VmAssignOwnerDialog = lazy(() =>
  import('@/features/vm/vm-assign-owner-dialog').then((m) => ({
    default: m.VmAssignOwnerDialog,
  }))
)
const VmDetailCard = lazy(() =>
  import('@/features/vm/vm-detail-card').then((m) => ({
    default: m.VmDetailCard,
  }))
)
const VmPackageDialog = lazy(() =>
  import('@/features/vm/vm-package-dialog').then((m) => ({
    default: m.VmPackageDialog,
  }))
)
const VmReauthDialog = lazy(() =>
  import('@/features/vm/vm-reauth-dialog').then((m) => ({
    default: m.VmReauthDialog,
  }))
)
const VmRecoveryDialog = lazy(() =>
  import('@/features/vm/vm-recovery-dialog').then((m) => ({
    default: m.VmRecoveryDialog,
  }))
)
const VmTestDialog = lazy(() =>
  import('@/features/vm/vm-test-dialog').then((m) => ({
    default: m.VmTestDialog,
  }))
)

/** 弹窗第一次打开时才下载，之后留在树上，关闭动画和焦点归还照常。 */
export function OnceOpened({
  open,
  children,
}: {
  open: boolean
  children: React.ReactNode
}) {
  const [opened, setOpened] = useState(open)
  if (open && !opened) setOpened(true)
  return opened ? <Suspense fallback={null}>{children}</Suspense> : null
}

// 只读布局不挂载弹窗，也不向行组件下发写请求或打开弹窗的回调。
const ignoreAction = () => {}
let readOnlyActionsCache: VmActions | undefined
const readOnlyActions = (): VmActions =>
  (readOnlyActionsCache ??= {
    readOnly: true,
    isAdmin: false,
    perms: vmPermsFor(undefined),
    openDetail: ignoreAction,
    openTest: ignoreAction,
    openStats: ignoreAction,
    openReauth: ignoreAction,
    openRecovery: ignoreAction,
    refreshToken: ignoreAction,
    recover: ignoreAction,
    refreshingId: null,
    recoveringId: null,
  })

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
  onReset?: (vm: Vm, trigger?: HTMLElement | null) => void
  onDelete?: (vm: Vm, trigger?: HTMLElement | null) => void
  children: React.ReactNode
}) {
  const qc = useQueryClient()
  const me = useQuery(meQueryOptions())
  // 与布局的 PanelCapabilitiesProvider 同源（同一份 `/me`）。路由守卫保证页面渲染前
  // `/me` 已返回；返回前 perms 本身就全部关闭，这里不再额外收成只读。
  const caps = me.data != null ? capabilitiesFor(me.data) : null
  const readOnly = caps?.readOnly === true
  const isAdmin = me.data?.role === 'admin'
  const isAfoMode =
    me.data?.backend_mode === 'afo' || me.data?.afo_mode?.enabled === true
  const perms = useMemo(() => vmPermsFor(me.data?.role), [me.data?.role])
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
  const [reauthId, setReauthId] = useState<string | null>(null)
  const [recoveryId, setRecoveryId] = useState<string | null>(null)
  const [packageTarget, setPackageTarget] = useState<{
    id: string
    kind: 'vm' | 'gemini'
  } | null>(null)
  const [assignId, setAssignId] = useState<string | null>(null)
  const [supplierTagId, setSupplierTagId] = useState<string | null>(null)
  const [subExpiryId, setSubExpiryId] = useState<string | null>(null)
  const [reclaimTarget, setReclaimTarget] = useState<Vm | null>(null)
  const [disableTarget, setDisableTarget] = useState<Vm | null>(null)
  const [recoverTarget, setRecoverTarget] = useState<Vm | null>(null)
  const disableReturnRef = useRef<HTMLElement | null>(null)
  const reauthReturnRef = useRef<HTMLElement | null>(null)
  const recoverReturnRef = useRef<HTMLElement | null>(null)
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

  const onToastError = (error: Error) => toast.error(error.message)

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
    onError: onToastError,
  })
  const {
    mutate: probeGeminiUsage,
    isPending: probeUsagePending,
    variables: probeUsageVars,
  } = useMutation({
    mutationFn: (vm: Vm) => probeGeminiEnvironmentUsage(vm.id),
    onSuccess: async (payload, vm) => {
      const updated = unwrapGeminiEnvironment(payload)
      if (updated) {
        await syncGeminiEnvironment(qc, updated)
      } else {
        await qc.invalidateQueries({ queryKey: GEMINI_INVENTORY_KEY })
      }
      toast.success(`已通过 agy /usage 更新额度 ${vm.name || vm.id}`)
    },
    onError: onToastError,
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
    onError: onToastError,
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
  const disableKey = ['panel', 'disable-gemini', disableTarget?.id]
  // React Query 通知组件更新 isPending 前，也要拦住连续确认和 Esc。
  const isDisabling = () => qc.isMutating({ mutationKey: disableKey }) > 0
  const {
    error: disableError,
    reset: resetDisable,
    mutate: disableGemini,
    isPending: disablePending,
    variables: disableVars,
  } = useMutation({
    mutationKey: disableKey,
    meta: { vmWrite: true },
    mutationFn: (vm: Vm) =>
      api(`${geminiResource(vm.id)}/disable`, { method: 'POST' }),
    onSuccess: async (_data, vm) => {
      await qc.invalidateQueries({ queryKey: GEMINI_INVENTORY_KEY })
      toast.success(`已停用 ${vm.name || vm.id}`)
      setDisableTarget((current) => (current === vm ? null : current))
    },
    onError: onToastError,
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
    onError: onToastError,
  })
  const {
    mutate: recoverState,
    isPending: recoverPending,
    variables: recoverVars,
  } = useMutation({
    meta: { vmWrite: true },
    mutationFn: (vm: Vm) => clearVmRestriction(vm),
    onSuccess: async (_data, vm) => {
      toast.success('已清除冷却 / 熔断并刷新状态')
      setRecoverTarget(null)
      await invalidate(vm)
    },
    onError: onToastError,
  })
  const {
    mutate: toggleActive,
    isPending: activePending,
    variables: activeVars,
  } = useMutation({
    mutationFn: ({ vm, active }: { vm: Vm; active: boolean }) =>
      api(
        `/api/panel/vms/${encodeURIComponent(vm.id)}/${active ? 'activate' : 'deactivate'}`,
        { method: 'POST' }
      ),
    onSuccess: async (_data, { vm, active }) => {
      toast.success(`${active ? '已设为活跃槽' : '已取消活跃槽'} ${vm.id}`)
      await invalidate(vm)
    },
    onError: onToastError,
  })
  const {
    mutate: setOwner,
    isPending: ownerPending,
    variables: ownerVars,
  } = useMutation({
    meta: { vmWrite: true },
    mutationFn: ({ vm, user_id }: { vm: Vm; user_id: string | null }) =>
      patchVmOwner(vm.id, user_id, Boolean(vm.gemini)),
    onSuccess: async (_data, { vm, user_id }) => {
      toast.success(user_id ? '已分配给租户' : '已收回进平台池')
      setAssignId(null)
      setReclaimTarget(null)
      await invalidate(vm)
    },
    onError: onToastError,
  })

  const busyId = (p: boolean, v?: { id: string } | null) =>
    p ? (v?.id ?? null) : null
  const ownerBusyId = busyId(ownerPending, ownerVars?.vm)
  const refreshingId = busyId(refreshPending, refreshVars)
  const probingUsageId = busyId(probeUsagePending, probeUsageVars)
  const pullingModelsId = busyId(pullModelsPending, pullModelsVars)
  const downloadingJsonId = busyId(downloadJsonPending, downloadJsonVars)
  const disablingId = busyId(disablePending, disableVars)
  const enablingId = busyId(enablePending, enableVars)
  const recoveringId = busyId(recoverPending, recoverVars)
  const activatingId = busyId(activePending, activeVars?.vm)

  const actions = useMemo<VmActions>(
    () => ({
      openDetail: (vm) =>
        vm.gemini
          ? setGeminiTarget({ vm, tab: 'account' })
          : setDetailId(vm.id),
      openTest: (vm) =>
        vm.gemini ? setGeminiTarget({ vm, tab: 'test' }) : setTestId(vm.id),
      openProxy: (vm) => {
        if (vm.gemini) setGeminiTarget({ vm, tab: 'proxy' })
      },
      ...(isAdmin
        ? {
            openPackage: (vm) =>
              setPackageTarget({
                id: vm.id,
                kind: vm.gemini ? 'gemini' : 'vm',
              }),
          }
        : {}),
      openStats: (vm) => setStatsId(vm.id),
      openReauth: (vm, trigger) => {
        if (!vm.gemini) return setReauthId(vm.id)
        reauthReturnRef.current = trigger ?? null
        setGeminiTarget({ vm, tab: 'account', reauthOpen: true })
      },
      openRecovery: (vm) => setRecoveryId(vm.id),
      refreshToken,
      probeGeminiUsage,
      pullModels,
      ...(isAdmin ? { downloadGeminiJson } : {}),
      disableGemini: (vm, trigger) => {
        resetDisable()
        disableReturnRef.current = trigger ?? null
        setDisableTarget(vm)
      },
      enableGemini,
      recover: (vm, trigger) => {
        recoverReturnRef.current = trigger ?? null
        setRecoverTarget(vm)
      },
      refreshingId,
      probingUsageId,
      pullingModelsId,
      downloadingJsonId,
      disablingId,
      enablingId,
      recoveringId,
      reset: onReset,
      remove: onDelete,
      activate: (vm) => toggleActive({ vm, active: true }),
      deactivate: (vm) => toggleActive({ vm, active: false }),
      activatingId,
      isAdmin,
      isAfoMode,
      perms,
      ...(isAdmin
        ? {
            openAssignOwner: (vm) => setAssignId(vm.id),
            reclaimOwner: (vm) => setReclaimTarget(vm),
            openSupplierTag: (vm) => setSupplierTagId(vm.id),
            openSubscriptionExpiry: (vm) => setSubExpiryId(vm.id),
            ownerBusyId,
          }
        : {}),
    }),
    [
      refreshToken,
      probeGeminiUsage,
      pullModels,
      downloadGeminiJson,
      resetDisable,
      enableGemini,
      refreshingId,
      probingUsageId,
      pullingModelsId,
      downloadingJsonId,
      disablingId,
      enablingId,
      recoveringId,
      onReset,
      onDelete,
      toggleActive,
      activatingId,
      isAdmin,
      isAfoMode,
      perms,
      ownerBusyId,
    ]
  )

  const closeGemini = useCloseGuard((open) => !open && setGeminiTarget(null))
  const liveGeminiTarget = geminiTarget
    ? (byId(geminiTarget.vm.id) ?? geminiTarget.vm)
    : null

  if (readOnly) {
    // 子树里读页面能力的共用组件（行展开明细、额度操作、调度开关）同样按只读渲染。
    return (
      <PanelCapabilitiesContext.Provider value={caps}>
        <VmActionsContext.Provider value={readOnlyActions()}>
          {children}
        </VmActionsContext.Provider>
      </PanelCapabilitiesContext.Provider>
    )
  }

  return (
    <VmActionsContext.Provider value={actions}>
      {children}
      {isAdmin && geminiTarget && liveGeminiTarget ? (
        <Dialog open onOpenChange={closeGemini}>
          <DialogContent
            className='max-h-[85dvh] overflow-y-auto sm:max-w-2xl'
            onCloseAutoFocus={(event) => {
              const trigger = reauthReturnRef.current
              reauthReturnRef.current = null
              if (!trigger?.isConnected) return
              event.preventDefault()
              trigger.focus({ preventScroll: true })
            }}
          >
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
            <Suspense fallback={<p role='status'>正在加载 Gemini 环境…</p>}>
              <GeminiEnvironments
                key={`${liveGeminiTarget.id}:${geminiTarget.tab}:${geminiTarget.reauthOpen ? 'reauth' : 'view'}`}
                environmentId={liveGeminiTarget.id}
                initialTab={geminiTarget.tab}
                initialReauthOpen={Boolean(geminiTarget.reauthOpen)}
                onDisable={(trigger) =>
                  actions.disableGemini?.(liveGeminiTarget, trigger)
                }
              />
            </Suspense>
          </DialogContent>
        </Dialog>
      ) : null}
      <OnceOpened open={detailId != null}>
        <VmDetailCard
          vm={byId(detailId)}
          accounts={accounts}
          onOpenChange={(open) => !open && setDetailId(null)}
        />
      </OnceOpened>
      <OnceOpened open={testId != null}>
        <VmTestDialog
          vm={byId(testId)}
          onOpenChange={(open) => !open && setTestId(null)}
        />
      </OnceOpened>
      <OnceOpened open={statsId != null}>
        <VmStatsDialog
          vm={byId(statsId)}
          accounts={accounts}
          onOpenChange={(open) => !open && setStatsId(null)}
        />
      </OnceOpened>
      <OnceOpened open={reauthId != null}>
        <VmReauthDialog
          vm={byId(reauthId)}
          onOpenChange={(open) => !open && setReauthId(null)}
        />
      </OnceOpened>
      <OnceOpened open={recoveryId != null}>
        <VmRecoveryDialog
          vm={byId(recoveryId)}
          open={recoveryId != null}
          onOpenChange={(open) => !open && setRecoveryId(null)}
        />
      </OnceOpened>
      <ConfirmDialog
        open={disableTarget != null}
        onOpenChange={(open) => {
          if (!open && !isDisabling()) setDisableTarget(null)
        }}
        title={`停用 Gemini 环境 ${disableTarget?.name || disableTarget?.id || ''}`}
        desc={
          <>
            环境 {disableTarget?.id} 将退出调度，重新启用后才能接收新请求。
            {disableTarget?.gemini?.auth_method === 'oauth' &&
              disableTarget.gemini.crag_license?.scope === 'host' &&
              '停用时将尝试释放宿主授权名额。若已释放，恢复推理需有效订阅并重新绑定名额。'}
            {disableError && (
              <span role='alert' className='block text-destructive'>
                {disableError.message}
              </span>
            )}
          </>
        }
        confirmText='停用环境'
        destructive
        isLoading={disablePending}
        returnFocusRef={disableReturnRef}
        handleConfirm={() => {
          if (disableTarget && !isDisabling()) disableGemini(disableTarget)
        }}
      />
      <ConfirmDialog
        open={recoverTarget != null}
        onOpenChange={(open) => !open && setRecoverTarget(null)}
        title='清除冷却 / 熔断'
        desc={
          recoverTarget
            ? `清除 ${recoverTarget.id} 冷却或熔断限制并恢复调度。`
            : ''
        }
        confirmText='确认清除'
        destructive
        isLoading={recoverPending}
        returnFocusRef={recoverReturnRef}
        handleConfirm={() => recoverTarget && recoverState(recoverTarget)}
      />
      {isAdmin && packageTarget ? (
        <Suspense fallback={null}>
          <VmPackageDialog
            key={`${packageTarget.kind}:${packageTarget.id}`}
            kind={packageTarget.kind}
            vmId={packageTarget.id}
            open
            onOpenChange={(open) => {
              if (!open) setPackageTarget(null)
            }}
          />
        </Suspense>
      ) : null}
      {isAdmin ? (
        <>
          <OnceOpened open={assignId != null}>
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
          </OnceOpened>
          <OnceOpened open={supplierTagId != null}>
            <SupplierTagDialog
              vm={byId(supplierTagId)}
              open={supplierTagId != null}
              onOpenChange={(open) => !open && setSupplierTagId(null)}
            />
          </OnceOpened>
          <OnceOpened open={subExpiryId != null}>
            <SubscriptionExpiryDialog
              vm={byId(subExpiryId)}
              open={subExpiryId != null}
              onOpenChange={(open) => !open && setSubExpiryId(null)}
            />
          </OnceOpened>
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
            confirmText='确认收回'
            destructive
            isLoading={ownerPending && ownerVars?.user_id === null}
            disabled={reclaimTarget != null && !canReclaimVm(reclaimTarget)}
            handleConfirm={() =>
              reclaimTarget && setOwner({ vm: reclaimTarget, user_id: null })
            }
          />
        </>
      ) : null}
    </VmActionsContext.Provider>
  )
}
