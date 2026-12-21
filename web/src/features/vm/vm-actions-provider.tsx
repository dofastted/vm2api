import { lazy, useEffect, useMemo, useRef, useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { useNavigate } from '@tanstack/react-router'
import type { UsageAccountRow } from '@/types/panel-usage'
import type { Vm } from '@/types/panel-vm'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { SupplierTagDialog } from '@/features/afo/supplier-tag-dialog'
import { meQueryOptions } from '@/features/auth/queries'
import { isReadOnlyRole } from '@/features/auth/read-only'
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
import {
  vmQueryOptions,
  vmsListQueryOptions,
  receiptId,
} from '@/features/vm/queries'
import { SubscriptionExpiryDialog } from '@/features/vm/subscription-expiry-dialog'
import {
  VmActionsContext,
  type VmActions,
} from '@/features/vm/vm-actions-context'
import { VmAssignOwnerDialog } from '@/features/vm/vm-assign-owner-dialog'
import { canReclaimVm, patchVmOwner } from '@/features/vm/vm-owner'
import { VmPackageDialog } from '@/features/vm/vm-package-dialog'
import { vmPermsFor } from '@/features/vm/vm-perms'
import { VmReauthDialog } from '@/features/vm/vm-reauth-dialog'
import { VmRecoveryDialog } from '@/features/vm/vm-recovery-dialog'
import { ListTestDialog } from '@/features/vm/vm-test-dialog'
import { expireSlotDraft, type JsonDrafts } from './slot-drafts'
import { batchActionPermissions } from './vm-action-permissions'
import { VmConfirmDialog } from './vm-confirm-dialog'
import { VmDialog, type VmDialogProps } from './vm-dialog'

// 统计弹窗带 recharts（约 100 KB gzip），只在点开时加载，不拖慢虚拟机列表和密钥页首屏。
const StatsBody = lazy(() =>
  import('@/features/vm/vm-stats-dialog').then((m) => ({
    default: m.StatsBody,
  }))
)

function writing(
  qc: ReturnType<typeof useQueryClient>,
  action: string,
  id: string
) {
  return (
    qc.isMutating({
      mutationKey: ['panel', action],
      predicate: (m) => (m.state.variables as { vm: Vm }).vm.id === id,
    }) > 0
  )
}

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
  const navigate = useNavigate()
  const me = useQuery(meQueryOptions())
  const isAdmin = me.data?.role === 'admin'
  const isAfoMode =
    me.data?.backend_mode === 'afo' || me.data?.afo_mode?.enabled === true
  const readOnly = isReadOnlyRole(me.data?.role)
  const perms = useMemo(() => vmPermsFor(me.data?.role), [me.data?.role])
  const recoverAllowed = batchActionPermissions(me.data?.role).recover
  const hasExternalSlots = slots !== undefined
  const list = useQuery({
    ...vmsListQueryOptions(),
    enabled: !hasExternalSlots,
    subscribed: !hasExternalSlots,
  })
  const [testId, setTestId] = useState<string | null>(null)
  const dialogReturnRef = useRef<HTMLElement | null>(null)
  const [statsId, setStatsId] = useState<string | null>(null)
  const [drafts] = useState<JsonDrafts>(() => new Map())
  const [reauthId, setReauthId] = useState<string | null>(null)
  const [recoveryId, setRecoveryId] = useState<string | null>(null)
  const [packageTarget, setPackageTarget] = useState<{
    id: string
    kind: 'vm' | 'gemini'
  } | null>(null)
  const [assignTarget, setAssignTarget] = useState<Vm | null>(null)
  const assignId = assignTarget?.id ?? null
  const [supplierTagId, setSupplierTagId] = useState<string | null>(null)
  const [subExpiryId, setSubExpiryId] = useState<string | null>(null)
  const [reclaimTarget, setReclaimTarget] = useState<Vm | null>(null)
  const [disableTarget, setDisableTarget] = useState<Vm | null>(null)
  const [recoverTarget, setRecoverTarget] = useState<Vm | null>(null)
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
    error: recoverError,
    reset: resetRecover,
    mutate: recoverState,
    isPending: recoverPending,
    variables: recoverVars,
  } = useMutation({
    mutationKey: ['panel', 'clear-restriction'],
    mutationFn: (vm: Vm) => clearVmRestriction(vm),
    onSuccess: async (_data, vm) => {
      toast.success('已清除冷却 / 熔断并刷新状态')
      setRecoverTarget((current) => (current === vm ? null : current))
      await invalidate(vm)
    },
    onError: onToastError,
  })
  const [activatingIds, setActivatingIds] = useState<string[]>([])
  const { mutate: changeActive } = useMutation({
    meta: { vmWrite: true },
    mutationKey: ['panel', 'vm-active'],
    mutationFn: ({ vm, active }: { vm: Vm; active: boolean }) =>
      api(
        `/api/panel/vms/${encodeURIComponent(vm.id)}/${active ? 'activate' : 'deactivate'}`,
        { method: 'POST' }
      ),
    onMutate: ({ vm }) => setActivatingIds((ids) => [...ids, vm.id]),
    onSuccess: async (data, { vm, active }) => {
      toast.success(
        `${active ? '已设为活跃槽' : '已取消活跃槽'} ${receiptId(data, vm.id)}`
      )
      await invalidate(vm)
    },
    onError: (error, { vm, active }) =>
      toast.error(
        `${vm.id} · ${active ? '设为活跃' : '取消活跃'}失败，${error.message}`
      ),
    onSettled: (_data, _error, { vm }) =>
      setActivatingIds((ids) => ids.filter((id) => id !== vm.id)),
  })
  const target = assignTarget ?? reclaimTarget
  const {
    error: ownerError,
    mutate: setOwner,
    isPending: ownerWriting,
    variables: ownerVars,
  } = useMutation({
    meta: { vmWrite: true },
    mutationKey: ['panel', 'vm-owner'],
    mutationFn: ({ vm, user_id }: { vm: Vm; user_id: string | null }) =>
      patchVmOwner(vm.id, user_id, Boolean(vm.gemini)),
    onSuccess: async (data, { vm, user_id }) => {
      toast.success(
        `${receiptId(data, vm.id)} · ${user_id ? '已分配给租户' : '已收回进平台池'}`
      )
      await invalidate(vm)
      setAssignTarget((current) => (current === vm ? null : current))
      setReclaimTarget((current) => (current === vm ? null : current))
    },
    onError: (error, { vm, user_id }) =>
      toast.error(
        `${receiptId((error as { data?: unknown }).data, vm.id)} · ${user_id ? '分配给租户' : '收回进平台池'}失败，${error.message}`
      ),
  })
  const ownerPending = ownerWriting && ownerVars?.vm === target

  const busyId = (p: boolean, v?: { id: string } | null) =>
    p ? (v?.id ?? null) : null
  const ownerBusyId = busyId(ownerPending, target)
  const refreshingId = busyId(refreshPending, refreshVars)
  const probingUsageId = busyId(probeUsagePending, probeUsageVars)
  const pullingModelsId = busyId(pullModelsPending, pullModelsVars)
  const downloadingJsonId = busyId(downloadJsonPending, downloadJsonVars)
  const disablingId = busyId(disablePending, disableVars)
  const enablingId = busyId(enablePending, enableVars)
  const recoveringId = busyId(recoverPending, recoverVars)

  const actions = useMemo<VmActions>(
    () => ({
      openDetail: (vm) => {
        if (readOnly) return
        vm.gemini
          ? void navigate({ to: '/vm/gemini/$id', params: { id: vm.id } })
          : void navigate({ to: '/vm/$id', params: { id: vm.id } })
      },
      openTest: (vm, trigger) => {
        if (vm.gemini)
          return void navigate({
            to: '/vm/gemini/$id',
            params: { id: vm.id },
            search: { action: 'test' },
          })
        dialogReturnRef.current = trigger ?? null
        setTestId(vm.id)
      },
      openProxy: (vm) => {
        if (vm.gemini)
          void navigate({
            to: '/vm/gemini/$id',
            params: { id: vm.id },
            search: { action: 'proxy' },
          })
      },
      ...(isAdmin
        ? {
            openPackage: (vm, trigger) => {
              dialogReturnRef.current = trigger ?? null
              setPackageTarget({
                id: vm.id,
                kind: vm.gemini ? 'gemini' : 'vm',
              })
            },
          }
        : {}),
      openStats: (vm, trigger) => {
        dialogReturnRef.current = trigger ?? null
        setStatsId(vm.id)
      },
      openReauth: (vm, trigger) => {
        if (vm.gemini)
          return void navigate({
            to: '/vm/gemini/$id',
            params: { id: vm.id },
            search: { action: 'reauth' },
          })
        dialogReturnRef.current = trigger ?? null
        setReauthId(vm.id)
      },
      openRecovery: (vm, trigger) => {
        dialogReturnRef.current = trigger ?? null
        setRecoveryId(vm.id)
      },
      refreshToken,
      probeGeminiUsage,
      pullModels,
      ...(isAdmin ? { downloadGeminiJson } : {}),
      disableGemini: (vm, trigger) => {
        resetDisable()
        dialogReturnRef.current = trigger ?? null
        setDisableTarget(vm)
      },
      enableGemini,
      recoverAllowed,
      recover: (vm, trigger) => {
        resetRecover()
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
      activate: (vm) => {
        if (!writing(qc, 'vm-active', vm.id)) changeActive({ vm, active: true })
      },
      deactivate: (vm) => {
        if (!writing(qc, 'vm-active', vm.id))
          changeActive({ vm, active: false })
      },
      activatingIds,
      isAdmin,
      isAfoMode,
      perms,
      readOnly,
      ...(isAdmin
        ? {
            openAssignOwner: (vm, trigger) => {
              dialogReturnRef.current = trigger ?? null
              // 每次打开独立持有快照，列表缓存复用同一 Vm 对象时也能识别旧回执。
              setAssignTarget({ ...vm })
            },
            reclaimOwner: (vm, trigger) => {
              dialogReturnRef.current = trigger ?? null
              setReclaimTarget({ ...vm })
            },
            openSupplierTag: (vm, trigger) => {
              dialogReturnRef.current =
                trigger ?? (document.activeElement as HTMLElement)
              setSupplierTagId(vm.id)
            },
            openSubscriptionExpiry: (vm, trigger) => {
              dialogReturnRef.current = trigger ?? null
              setSubExpiryId(vm.id)
            },
            ownerBusyId,
          }
        : {}),
    }),
    [
      readOnly,
      navigate,
      recoverAllowed,
      resetRecover,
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
      changeActive,
      qc,
      activatingIds,
      isAdmin,
      isAfoMode,
      perms,
      ownerBusyId,
    ]
  )

  const recoveryVm = byId(recoveryId)
  const statsVm = byId(statsId)
  const packageVm = byId(packageTarget?.id ?? null)
  useEffect(() => {
    if (packageTarget && !packageVm) setPackageTarget(null)
    if (statsId && !statsVm) setStatsId(null)
    if (supplierTagId && !items?.some((vm) => vm.id === supplierTagId))
      setSupplierTagId(null)
    if (subExpiryId && !items?.some((vm) => vm.id === subExpiryId))
      setSubExpiryId(null)
  }, [
    items,
    packageTarget,
    packageVm,
    statsId,
    statsVm,
    supplierTagId,
    subExpiryId,
  ])
  useEffect(() => {
    for (const id of drafts.keys()) {
      const vm = items?.find((item) => item.id === id)
      expireSlotDraft(drafts, id, vm)
    }
  }, [items, drafts])
  const current = byId(target?.id ?? null)
  const ownerChanged = Boolean(
    target &&
    (!current ||
      target.owner_user_id !== current.owner_user_id ||
      target.origin !== current.origin)
  )
  useEffect(() => {
    if (ownerChanged && (!current || !ownerPending)) {
      setAssignTarget(null)
      setReclaimTarget(null)
      if (!ownerPending) toast.warning('槽位或属主已变化，请重新核对。')
    }
  }, [ownerChanged, ownerPending, current])
  function submitOwner(user_id: string | null) {
    if (!target || ownerChanged || ownerPending) return
    if (writing(qc, 'vm-owner', target.id)) {
      toast.info('该槽位正在变更归属，请稍后重试。')
      return
    }
    setOwner({ vm: target, user_id })
  }

  return (
    <VmActionsContext.Provider value={actions}>
      {children}
      {perms.test && (
        <ListDialogSessions
          items={items}
          id={testId}
          onClose={setTestId}
          dialog={ListTestDialog}
          returnFocusRef={dialogReturnRef}
        />
      )}
      {statsVm && (
        <VmDialog
          vm={statsVm}
          expanded
          open
          title='查看统计'
          returnFocusRef={dialogReturnRef}
          onOpenChange={(open) => !open && setStatsId(null)}
        >
          <StatsBody vm={statsVm} accounts={accounts} />
        </VmDialog>
      )}
      {perms.credential && (
        <ListDialogSessions
          items={items}
          id={reauthId}
          onClose={setReauthId}
          dialog={VmReauthDialog}
          returnFocusRef={dialogReturnRef}
        />
      )}
      {perms.power && recoveryVm && (
        <VmRecoveryDialog
          vm={recoveryVm}
          open
          returnFocusRef={dialogReturnRef}
          onOpenChange={(open) => !open && setRecoveryId(null)}
        />
      )}
      <VmConfirmDialog
        vm={disableTarget}
        error={disableError}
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
          </>
        }
        confirmText='停用环境'
        destructive
        isLoading={disablePending}
        returnFocusRef={dialogReturnRef}
        handleConfirm={() => {
          if (disableTarget && !isDisabling()) disableGemini(disableTarget)
        }}
      />
      <VmConfirmDialog
        vm={recoverTarget}
        error={recoverError}
        open={recoverTarget != null}
        onOpenChange={(open) => !open && setRecoverTarget(null)}
        title='清除冷却 / 熔断'
        desc={
          recoverTarget?.gemini
            ? `清除 ${recoverTarget.id} 冷却或熔断限制并恢复调度。`
            : `清除冷却或熔断限制并恢复调度。${recoverTarget?.restriction_reason === 'kernel_faulted' ? '将重启服务，中断在途对话。' : ''}`
        }
        confirmText='确认清除'
        isLoading={recoverPending}
        returnFocusRef={recoverReturnRef}
        handleConfirm={() =>
          recoverTarget &&
          !qc.isMutating({ mutationKey: ['panel', 'clear-restriction'] }) &&
          recoverState(recoverTarget)
        }
      />
      {isAdmin && packageTarget && packageVm ? (
        <VmPackageDialog
          key={`${packageTarget.kind}:${packageTarget.id}`}
          kind={packageTarget.kind}
          vm={packageVm}
          returnFocusRef={dialogReturnRef}
          drafts={drafts}
          vmId={packageTarget.id}
          open
          onOpenChange={(open) => {
            if (!open)
              setPackageTarget((current) =>
                current === packageTarget ? null : current
              )
          }}
        />
      ) : null}
      {isAdmin ? (
        <>
          <VmAssignOwnerDialog
            key={assignId}
            vm={byId(assignId)}
            returnFocusRef={dialogReturnRef}
            open={assignId != null}
            pending={ownerPending && ownerVars?.user_id != null}
            onOpenChange={(open) =>
              !open && !ownerPending && setAssignTarget(null)
            }
            onConfirm={submitOwner}
          />
          <ListDialogSessions
            items={items}
            id={supplierTagId}
            dialog={ListSupplier}
            onClose={setSupplierTagId}
            returnFocusRef={dialogReturnRef}
          />
          <ListDialogSessions
            items={items}
            id={subExpiryId}
            dialog={ListExpiry}
            onClose={setSubExpiryId}
            returnFocusRef={dialogReturnRef}
          />
          <VmConfirmDialog
            vm={reclaimTarget}
            error={ownerVars?.vm === target ? ownerError : null}
            returnFocusRef={dialogReturnRef}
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
            disabled={ownerChanged || !current || !canReclaimVm(current)}
            handleConfirm={() =>
              !ownerChanged &&
              current &&
              canReclaimVm(current) &&
              reclaimTarget &&
              submitOwner(null)
            }
          />
        </>
      ) : null}
    </VmActionsContext.Provider>
  )
}

/** 仅保活本页打开过且仍在列表中的槽位，离页后一起丢弃内存草稿。 */
function ListDialogSessions({
  items,
  id,
  onClose,
  dialog: DialogComponent,
  returnFocusRef,
}: {
  items: Vm[] | undefined
  id: string | null
  onClose: React.Dispatch<React.SetStateAction<string | null>>
  dialog: React.ComponentType<VmDialogProps>
  returnFocusRef: React.RefObject<HTMLElement | null>
}) {
  const [visited, setVisited] = useState<string[]>([])
  if (id && !visited.includes(id)) setVisited([...visited, id])
  return items
    ?.filter((vm) => visited.includes(vm.id))
    .map((vm) => (
      <DialogComponent
        key={vm.id}
        vm={vm}
        open={vm.id === id}
        returnFocusRef={returnFocusRef}
        onOpenChange={(open) => {
          if (!open) onClose((current) => (current === vm.id ? null : current))
        }}
      />
    ))
}

function ListSupplier(props: VmDialogProps) {
  return (
    <SupplierTagDialog
      {...props}
      slotDialog={!props.vm.gemini}
      preserveDraft={!props.vm.gemini}
    />
  )
}
function ListExpiry(props: VmDialogProps) {
  return (
    <SubscriptionExpiryDialog {...props} preserveDraft={!props.vm.gemini} />
  )
}
