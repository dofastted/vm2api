import {
  lazy,
  Suspense,
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
} from 'react'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import { Link } from '@tanstack/react-router'
import { VIEW_TITLES } from '@/config/nav'
import type { Vm, VmProxySnap } from '@/types/panel-vm'
import { Plus, Download } from 'lucide-react'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { consumeSubmitEnter } from '@/lib/submit-enter'
import { cn } from '@/lib/utils'
import { useNow } from '@/hooks/use-now'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Tabs } from '@/components/ui/tabs'
import { ChoiceTiles } from '@/components/choice-tiles'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { EmptyState } from '@/components/empty-state'
import { PageHeader } from '@/components/page-header'
import { SlotIdentity } from '@/components/platform-chip'
import { QueryGate } from '@/components/query-gate'
import { SupplierFilterSelect } from '@/features/afo/supplier-filter'
import {
  buildSupplierFilterOptions,
  matchesSupplierFilter,
  type SupplierFilterValue,
} from '@/features/afo/types'
import { meQueryOptions } from '@/features/auth/queries'
import type { GeminiEnvironment } from '@/features/import/gemini-environments'
import {
  geminiInventoryOptions,
  geminiPayloadIssue,
} from '@/features/import/gemini-operations'
import { GeminiStartupStatus } from '@/features/import/gemini-startup-status'
import { proxiesQueryOptions } from '@/features/proxies/queries'
import { GeminiMaintenanceLink } from '@/features/settings/gemini-maintenance-link'
import {
  buildProxyMap,
  geminiSlot,
  geminiSlotExpiryEpoch,
  hasGeminiPendingExpiry,
} from '@/features/vm/gemini-slot'
import { VmListSkeleton } from '@/features/vm/list-skeleton'
import { slotAccount, vmsListQueryOptions } from '@/features/vm/queries'
import { usePoolSeatStream } from '@/features/vm/use-pool-seat-stream'
import { VmActionsProvider } from '@/features/vm/vm-actions-provider'
import { VmBatchBar } from '@/features/vm/vm-batch-bar'
import { VmBatchDialog, VM_RESET_CHOICES } from '@/features/vm/vm-batch-dialog'
import {
  batchActionPermissions,
  canUseVmBatch,
  toggleRangeSelection,
  type VmBatchAction,
  type VmBatchSelection,
} from '@/features/vm/vm-batch-model'
import { vmPermsFor } from '@/features/vm/vm-perms'
import { GeminiDeleteDialog } from './gemini-delete-dialog'
import {
  readListViewState,
  trackListViewScroll,
  type ListViewFilters,
} from './list-view-state'
import { resetNotice } from './reset-start-copy'
import { useVmWrite } from './use-vm-write'
import { vmConfirmClass } from './vm-confirm-dialog'
import { VmDeleteDialog } from './vm-delete-dialog'
import { VmDialog } from './vm-dialog'
import {
  readPreferences,
  savePreferences,
  type ListPreferences,
} from './vm-list-columns'
import { pageRows, VmTable } from './vm-list-table'
import { applicableSort, VmListToolbar } from './vm-list-toolbar'
import { VmOverview, VmVendorTabs } from './vm-overview'
import {
  filterVms,
  sortVms,
  type VmZoneFilter,
  type VmKindFilter,
  type VmSortKey,
} from './vm-table'
import { VmWriteGuard } from './vm-write-guard'

const CreateVmDialog = lazy(() =>
  import('./create-vm-dialog').then((m) => ({ default: m.CreateVmDialog }))
)

export function VmListEmptyState({
  hasSlots,
  canCreate,
  onClearFilters,
  onCreate,
}: {
  hasSlots: boolean
  canCreate: boolean
  onClearFilters: () => void
  onCreate: (e?: { currentTarget?: EventTarget | null }) => void
}) {
  if (hasSlots) {
    return (
      <EmptyState
        reason='没有符合当前筛选的槽位。'
        actionLabel='清除筛选'
        onAction={onClearFilters}
      />
    )
  }
  return (
    <EmptyState
      reason='暂无槽位，创建一个开始使用。'
      actionLabel={canCreate ? '创建' : undefined}
      onAction={canCreate ? onCreate : undefined}
    />
  )
}

export function VmListPage() {
  const me = useQuery(meQueryOptions())
  const vmsQ = useQuery(vmsListQueryOptions(5000))
  const isAdmin = me.data?.role === 'admin'
  const gemini = useQuery({ ...geminiInventoryOptions(), enabled: isAdmin })
  const proxies = useQuery({ ...proxiesQueryOptions(), enabled: isAdmin })
  usePoolSeatStream()
  const qc = useQueryClient()
  // 视图从上次离开本页时的样子接着来（槽位详情的「虚拟机列表」、浏览器后退），
  // 不必每次都重新点一遍筛选项、翻回原来那一页。
  const [savedView] = useState(readListViewState)
  const [q, setQ] = useState(savedView?.q ?? '')
  const [filter, setFilter] = useState<VmZoneFilter>(savedView?.filter ?? 'all')
  const [kind, setKind] = useState<VmKindFilter>(savedView?.kind ?? 'all')
  const [supplierFilter, setSupplierFilter] = useState<SupplierFilterValue>(
    savedView?.supplierFilter ?? 'all'
  )
  const [page, setPage] = useState(savedView?.page ?? 1)
  const [sort, setSort] = useState<VmSortKey>(savedView?.sort ?? 'default')
  const [dir, setDir] = useState<'asc' | 'desc'>(savedView?.dir ?? 'asc')
  // 卸载时整体写一次，而不是每改一项写一次；滚动位置由 trackListViewScroll 边滚边记。
  const viewRef = useRef<ListViewFilters>({
    q,
    filter,
    kind,
    supplierFilter,
    page,
    sort,
    dir,
  })
  viewRef.current = {
    q,
    filter,
    kind,
    supplierFilter,
    page,
    sort,
    dir,
  }
  useEffect(() => trackListViewScroll(() => viewRef.current), [])
  // 回到本页时滚到离开前的位置。等列表拿到数据再滚（页面不够高会被夹掉），并且放到下一帧，
  // 让过路由器「跳转后回到顶部」的那一次。Gemini 页签的槽来自另一份清单，要一起等。
  const scrollRestored = useRef(false)
  const vmsLoaded =
    vmsQ.data !== undefined &&
    (kind !== 'gemini' || !isAdmin || gemini.data !== undefined)
  useEffect(() => {
    const saved = savedView
    if (!vmsLoaded || !saved || saved.scrollY <= 0) return
    const frame = requestAnimationFrame(() => {
      if (scrollRestored.current) return
      scrollRestored.current = true
      window.scrollTo(0, saved.scrollY)
    })
    return () => cancelAnimationFrame(frame)
  }, [vmsLoaded, savedView])
  const [resetTarget, setResetTarget] = useState<Vm | null>(null)
  const [resetMode, setResetMode] = useState<'keep' | 'traits'>('keep')
  const [resetInput, setResetInput] = useState('')
  const [deleteTarget, setDeleteTarget] = useState<Vm | null>(null)
  const [createOpen, setCreateOpen] = useState<boolean | null>(null)
  const createTriggerRef = useRef<HTMLElement | null>(null)
  const resetInputRef = useRef<HTMLInputElement>(null)
  const actionReturnRef = useRef<HTMLElement | null>(null)
  const openCreate = (e?: { currentTarget?: EventTarget | null }) => {
    if (createOpen) return
    const active =
      typeof document !== 'undefined' ? document.activeElement : null
    const target = e?.currentTarget ?? active
    createTriggerRef.current = target instanceof HTMLElement ? target : null
    setCreateOpen(true)
  }
  const [batchMode, setBatchMode] = useState(false)
  const [selectedIds, setSelectedIds] = useState<Set<string>>(() => new Set())
  const [selectAnchor, setSelectAnchor] = useState<string | null>(null)
  const batchTrigger = useRef<HTMLButtonElement | null>(null)
  const batchExit = useRef<HTMLButtonElement | null>(null)
  const [batchAction, setBatchAction] = useState<VmBatchAction | null>(null)
  const resetVm = useVmWrite(
    ({ id }: { id: string; mode: 'keep' | 'traits' }) => id,
    '重建槽位',
    {
      mutationFn: ({ id, mode }: { id: string; mode: 'keep' | 'traits' }) =>
        api(`/api/panel/vms/${encodeURIComponent(id)}/reset`, {
          method: 'POST',
          body: JSON.stringify({ mode }),
        }),
      onSuccess: async (data, { mode, id }) => {
        const notice = resetNotice(mode, id, data)
        toast[notice.level](notice.message)
        setResetTarget(null)
        setResetInput('')
        await qc.invalidateQueries({ queryKey: vmsListQueryOptions().queryKey })
      },
      onError: (error: Error) => toast.error(error.message),
    }
  )
  // `stampVmBilling` 写入了今日/5h/7d/累计计费字段但未单独回传 `today_output_tokens`，
  // 直接由 `today_tokens` 扣除输入与缓存反推，免去每 5s 冗余轮询 `/api/panel/usage`。
  const vms: Vm[] = useMemo(
    () =>
      (vmsQ.data?.items || []).map((vm) => {
        if (vm.today_output_tokens != null || vm.today_tokens == null) return vm
        const derivedOut = Math.max(
          0,
          Number(vm.today_tokens) -
            Number(vm.today_input_tokens || 0) -
            Number(vm.today_cache_read_tokens || 0) -
            Number(vm.today_cache_creation_tokens || 0)
        )
        return { ...vm, today_output_tokens: derivedOut }
      }),
    [vmsQ.data?.items]
  )
  const geminiInventory = isAdmin ? gemini.data : undefined
  const geminiNeedsMaintenance =
    gemini.isError ||
    (geminiInventory &&
      (!geminiInventory.available ||
        !!geminiPayloadIssue(geminiInventory) ||
        !!geminiInventory.oauth_runtime_issue))
  const proxyById = useMemo(
    () => buildProxyMap(proxies.data?.proxies),
    [proxies.data?.proxies]
  )
  const geminiHostKey = geminiInventory
    ? `${geminiInventory.available ? 1 : 0}|${geminiInventory.payload_issue ?? ''}|${geminiInventory.payload_state ?? ''}|${geminiInventory.release_activated ?? ''}|${geminiInventory.oauth_runtime_issue ?? ''}`
    : ''
  const geminiHasPendingExpiry = useMemo(
    () =>
      Boolean(
        geminiInventory?.available &&
        hasGeminiPendingExpiry(geminiInventory.environments)
      ),
    [geminiInventory]
  )
  const geminiClockNow = useNow(60_000, geminiHasPendingExpiry)
  const geminiSlotCacheRef = useRef<
    Map<
      string,
      {
        env: GeminiEnvironment
        proxy: VmProxySnap | undefined
        hostKey: string
        expiryEpoch: number
        slot: Vm
      }
    >
  >(new Map())
  const slots = useMemo(() => {
    if (!geminiInventory?.available) {
      geminiSlotCacheRef.current.clear()
      return vms
    }
    const prevCache = geminiSlotCacheRef.current
    const nextCache = new Map<
      string,
      {
        env: GeminiEnvironment
        proxy: VmProxySnap | undefined
        hostKey: string
        expiryEpoch: number
        slot: Vm
      }
    >()
    const geminiSlots = geminiInventory.environments.map((environment) => {
      const proxy = proxyById.get(environment.proxy_id)
      const expiryEpoch = geminiSlotExpiryEpoch(environment, geminiClockNow)
      const cached = prevCache.get(environment.id)
      if (
        cached &&
        cached.env === environment &&
        cached.proxy === proxy &&
        cached.hostKey === geminiHostKey &&
        cached.expiryEpoch === expiryEpoch
      ) {
        nextCache.set(environment.id, cached)
        return cached.slot
      }
      const slot = geminiSlot(
        environment,
        geminiInventory,
        proxyById,
        geminiClockNow
      )
      nextCache.set(environment.id, {
        env: environment,
        proxy,
        hostKey: geminiHostKey,
        expiryEpoch,
        slot,
      })
      return slot
    })
    geminiSlotCacheRef.current = nextCache
    return [...vms, ...geminiSlots]
  }, [vms, geminiInventory, proxyById, geminiHostKey, geminiClockNow])
  const poolQueue = vmsQ.data?.pool_queue
  const canCreate =
    me.data?.role === 'admin' ||
    (me.data?.role === 'user' && (me.data.vm_create_quota || 0) > 0)
  const perms = useMemo(() => vmPermsFor(me.data?.role), [me.data?.role])
  const batchPerms = useMemo(
    () => batchActionPermissions(me.data?.role),
    [me.data?.role]
  )
  const canBatch = canUseVmBatch(me.data?.role)
  const isAfoMode =
    me.data?.backend_mode === 'afo' || me.data?.afo_mode?.enabled === true
  const activeKind = !isAdmin && kind === 'gemini' ? 'all' : kind
  const [preferences, setPreferences] = useState<
    Partial<Record<VmKindFilter, ListPreferences>>
  >({})
  const layout = useMemo(
    () => preferences[activeKind] ?? readPreferences(activeKind),
    [preferences, activeKind]
  )
  function changeLayout(next: ListPreferences) {
    setPreferences((prev) => ({ ...prev, [activeKind]: next }))
    try {
      savePreferences(activeKind, next)
    } catch {
      toast.error('浏览器无法保存列表设置，本页内仍生效', {
        id: 'vm-list-storage',
      })
    }
  }
  const scoped = useMemo(
    () => filterVms(slots, '', 'all', activeKind),
    [slots, activeKind]
  )
  const list = useMemo(() => {
    const filtered = filterVms(scoped, q, filter).filter((vm) =>
      matchesSupplierFilter(vm, supplierFilter)
    )
    return sortVms(filtered, sort, dir)
  }, [scoped, q, filter, supplierFilter, sort, dir])
  // 从存储里恢复出来的供应商筛选，对应的供应商可能已经不在了（那批槽都删了）。下拉对
  // 不认识的值只会显示「全部供应商」，列表却是空的，所以直接退回「全部」。
  useEffect(() => {
    if (!vmsLoaded || supplierFilter === 'all' || supplierFilter === 'untagged')
      return
    const known = buildSupplierFilterOptions(scoped).options.some(
      (option) => option.id === supplierFilter
    )
    if (!known) setSupplierFilter('all')
  }, [vmsLoaded, supplierFilter, scoped])
  function changeFilter(next: VmZoneFilter) {
    setFilter(next)
    setPage(1)
  }
  function clearFilters() {
    setQ('')
    changeFilter('all')
    setSupplierFilter('all')
  }
  const slotById = useMemo(
    () => new Map(slots.map((vm) => [vm.id, vm])),
    [slots]
  )
  const liveSelectedIds = useMemo(() => {
    if (!selectedIds.size) return new Set<string>()
    const next = new Set<string>()
    for (const id of selectedIds) {
      if (slotById.has(id)) next.add(id)
    }
    return next
  }, [selectedIds, slotById])
  const selectedVms = useMemo(() => {
    const out: Vm[] = []
    for (const id of liveSelectedIds) {
      const vm = slotById.get(id)
      if (vm) out.push(vm)
    }
    return out
  }, [liveSelectedIds, slotById])
  const visibleIdSet = useMemo(() => new Set(list.map((vm) => vm.id)), [list])
  const hiddenSelectedCount = useMemo(() => {
    let n = 0
    for (const id of liveSelectedIds) {
      if (!visibleIdSet.has(id)) n += 1
    }
    return n
  }, [liveSelectedIds, visibleIdSet])
  const orderedVisibleIds = useMemo(
    () => pageRows(list, page).rows.map((vm) => vm.id),
    [list, page]
  )
  const orderedVisibleIdsRef = useRef(orderedVisibleIds)
  orderedVisibleIdsRef.current = orderedVisibleIds
  const selectAnchorRef = useRef(selectAnchor)
  selectAnchorRef.current = selectAnchor
  const handleToggleSelect = useCallback((id: string, shiftKey = false) => {
    setSelectedIds((prev) =>
      toggleRangeSelection(
        orderedVisibleIdsRef.current,
        prev,
        id,
        selectAnchorRef.current,
        shiftKey
      )
    )
    setSelectAnchor(id)
  }, [])
  const handleToggleManySelect = useCallback(
    (ids: string[], select: boolean) => {
      setSelectedIds((prev) => {
        const next = new Set(prev)
        for (const id of ids) {
          if (select) next.add(id)
          else next.delete(id)
        }
        return next
      })
    },
    []
  )
  const exitBatchMode = useCallback(() => {
    setBatchMode(false)
    setSelectedIds(new Set())
    setSelectAnchor(null)
    setBatchAction(null)
  }, [])
  const batchSelection: VmBatchSelection | undefined = useMemo(
    () =>
      canBatch && batchMode
        ? {
            selectedIds: liveSelectedIds,
            onToggle: handleToggleSelect,
            onToggleMany: handleToggleManySelect,
          }
        : undefined,
    [
      canBatch,
      batchMode,
      liveSelectedIds,
      handleToggleSelect,
      handleToggleManySelect,
    ]
  )
  const deletingVm =
    deleteTarget && !deleteTarget.gemini
      ? vms.find((item) => item.id === deleteTarget.id)
      : null

  const handleOpenReset = useCallback(
    (vm: Vm, trigger?: HTMLElement | null) => {
      actionReturnRef.current = trigger ?? null
      setResetInput('')
      setResetMode('keep')
      setResetTarget(vm)
    },
    []
  )
  const handleOpenDelete = useCallback(
    (vm: Vm, trigger?: HTMLElement | null) => {
      actionReturnRef.current = trigger ?? null
      setDeleteTarget(vm)
    },
    []
  )

  const headerExtra = (
    <div className='flex flex-wrap items-center gap-1.5 sm:gap-2.5'>
      {poolQueue ? (
        <span
          className={cn(
            'text-xs text-muted-foreground tabular-nums',
            poolQueue.global_queue_depth > 0 &&
              'text-[color:var(--status-warn)]'
          )}
          title='还没落到任何 VM、在等空闲会话占位的 Claude 请求数 / 允许排队数量（上限按全部排队请求计，含各 VM 上的排队，见状态列）'
        >
          全局排队 {poolQueue.global_queue_depth}/{poolQueue.queue_max}
        </span>
      ) : null}

      {isAdmin ? (
        <Button asChild variant='outline'>
          <Link to='/import' search={{ tab: 'gemini' }}>
            <Download /> 导入 Gemini
          </Link>
        </Button>
      ) : null}
      {isAdmin && activeKind !== 'gemini' && geminiNeedsMaintenance ? (
        <GeminiMaintenanceLink />
      ) : null}
      {canCreate ? (
        <Button onClick={openCreate}>
          <Plus /> 创建槽位
        </Button>
      ) : null}
    </div>
  )

  const resetCurrent = vms.find((vm) => vm.id === resetTarget?.id)
  const resetAccount = resetTarget && slotAccount(resetTarget)
  const staleReset =
    !!resetTarget &&
    !!resetAccount &&
    (!resetCurrent ||
      slotAccount(resetCurrent, resetAccount).key !== resetAccount.key ||
      resetCurrent.node_id !== resetTarget.node_id ||
      resetCurrent.runtime_type !== resetTarget.runtime_type)
  useEffect(() => {
    if (staleReset && !resetVm.isPending) {
      setResetTarget(null)
      setResetInput('')
      toast.warning('重建对象已变化，请重新确认。')
    }
  }, [staleReset, resetVm.isPending])
  const submitReset = () =>
    !staleReset &&
    perms.admin &&
    resetTarget &&
    !resetVm.isPending &&
    resetInput.trim() === resetTarget.id &&
    resetVm.mutate({ id: resetTarget.id, mode: resetMode })

  const refreshSlots = () => {
    void vmsQ.refetch()
    if (isAdmin) void gemini.refetch()
  }
  const pageBody = (
    <VmWriteGuard>
      <Tabs
        value={activeKind}
        className='@container/vms gap-3 sm:gap-5'
        onValueChange={(next) => {
          const nextKind = next as VmKindFilter
          setKind(nextKind)
          if (!applicableSort(sort, nextKind)) setSort('default')
          exitBatchMode()
          clearFilters()
        }}
      >
        <VmVendorTabs vms={slots} showGoogle={isAdmin}>
          {activeKind === 'gemini' && gemini.isError && (
            <GeminiMaintenanceLink />
          )}
          <QueryGate
            loading={
              activeKind === 'gemini'
                ? gemini.isLoading
                : vmsQ.isLoading ||
                  (!vmsQ.error &&
                    isAdmin &&
                    gemini.isLoading &&
                    activeKind === 'all' &&
                    !vms.length)
            }
            error={activeKind === 'gemini' ? gemini.error : vmsQ.error}
            onRetry={refreshSlots}
            skeleton={<VmListSkeleton />}
          >
            {activeKind === 'gemini' &&
            geminiInventory &&
            geminiNeedsMaintenance ? (
              <GeminiStartupStatus inventory={geminiInventory} />
            ) : null}
            {isAdmin && activeKind === 'all' && gemini.isError ? (
              <p role='alert' className='mb-2 text-sm text-destructive'>
                读取 Google 环境失败，当前仅显示其他厂牌。
                <Button variant='link' onClick={() => void gemini.refetch()}>
                  重试
                </Button>
              </p>
            ) : null}
            <VmOverview
              kind={activeKind}
              vms={scoped}
              filter={filter}
              onFilter={changeFilter}
            />
            <section
              className='mt-3 min-w-0 [--vm-offset:calc(var(--app-header-height)+var(--vm-toolbar-height,56px)+8px)] sm:mt-5 @min-[920px]/vms:rounded-xl @min-[920px]/vms:border @min-[920px]/vms:bg-card @min-[920px]/vms:shadow-xs @min-[920px]/vms:[--vm-offset:112px] [&_:focus:not(search_*)]:scroll-mt-[var(--vm-offset)]'
              onFocusCapture={({ currentTarget, target }) => {
                // React 也会转发 Portal 的焦点事件，弹窗和工具栏自行管理滚动。
                if (
                  !currentTarget.contains(target) ||
                  target.closest(
                    'search, [role="dialog"], [role="alertdialog"], [data-radix-popper-content-wrapper]'
                  )
                )
                  return
                target.scrollIntoView({ block: 'nearest' })
              }}
            >
              <VmListToolbar
                kind={activeKind}
                layout={layout}
                onLayout={changeLayout}
                q={q}
                onSearch={(value) => {
                  setQ(value)
                  setPage(1)
                }}
                filter={filter}
                onFilter={changeFilter}
                sort={sort}
                dir={dir}
                onSort={(key, direction) => {
                  setSort(key)
                  setDir(direction)
                  setPage(1)
                }}
                canBatch={canBatch}
                batchMode={batchMode}
                onBatch={() => {
                  if (batchMode) exitBatchMode()
                  else setBatchMode(true)
                }}
                refreshing={vmsQ.isFetching || (isAdmin && gemini.isFetching)}
                onRefresh={refreshSlots}
              >
                <SupplierFilterSelect
                  slots={scoped}
                  value={supplierFilter}
                  onChange={(value) => {
                    setSupplierFilter(value)
                    setPage(1)
                  }}
                  forceShow={isAfoMode}
                />
              </VmListToolbar>
              {canBatch && batchMode ? (
                <VmBatchBar
                  visibleVms={list}
                  pageIds={orderedVisibleIds}
                  selectedVms={selectedVms}
                  hiddenSelectedCount={hiddenSelectedCount}
                  perms={batchPerms}
                  onSelectIds={(ids, mode) => {
                    if (mode === 'replace') {
                      setSelectedIds(new Set(ids))
                      setSelectAnchor(null)
                      return
                    }
                    const allIn =
                      ids.length > 0 &&
                      ids.every((id) => liveSelectedIds.has(id))
                    setSelectedIds((prev) => {
                      const next = new Set(prev)
                      for (const id of ids) {
                        if (allIn) next.delete(id)
                        else next.add(id)
                      }
                      return next
                    })
                  }}
                  onClear={() => {
                    setSelectedIds(new Set())
                    setSelectAnchor(null)
                  }}
                  onTrigger={(nextAction, button) => {
                    batchTrigger.current = button
                    setBatchAction(nextAction)
                  }}
                  onExit={exitBatchMode}
                  exitRef={batchExit}
                />
              ) : null}
              <VmActionsProvider
                slots={slots}
                onReset={perms.admin ? handleOpenReset : undefined}
                onDelete={perms.remove ? handleOpenDelete : undefined}
              >
                {list.length ? (
                  <VmTable
                    kind={activeKind}
                    layout={layout}
                    vms={list}
                    maxTokens={scoped.reduce(
                      (peak, vm) => Math.max(peak, vm.today_tokens ?? 0),
                      0
                    )}
                    page={page}
                    onPage={setPage}
                    selection={batchSelection}
                  />
                ) : (
                  <VmListEmptyState
                    hasSlots={scoped.length > 0}
                    canCreate={canCreate}
                    onClearFilters={clearFilters}
                    onCreate={openCreate}
                  />
                )}
              </VmActionsProvider>
            </section>
          </QueryGate>
        </VmVendorTabs>
      </Tabs>
      <ConfirmDialog
        open={!!resetTarget && perms.admin}
        onOpenChange={(open) => {
          if (!open) {
            setResetTarget(null)
            setResetInput('')
          }
        }}
        title='重建槽位'
        className={vmConfirmClass}
        desc={
          resetTarget ? (
            <>
              <SlotTargetHead target={resetTarget} />
              <p className='mt-2'>换用当前 kernel、cli-node 与 Go 遥测容器。</p>
            </>
          ) : (
            ''
          )
        }
        confirmText={resetMode === 'keep' ? '保留原数据重建' : '重建新特征'}
        destructive={resetMode === 'traits'}
        disabled={staleReset || resetInput.trim() !== resetTarget?.id}
        isLoading={resetVm.isPending}
        initialFocusRef={resetInputRef}
        returnFocusRef={actionReturnRef}
        handleConfirm={submitReset}
      >
        <fieldset disabled={resetVm.isPending}>
          <ChoiceTiles
            label='重建方式'
            value={resetMode}
            onChange={setResetMode}
            choices={VM_RESET_CHOICES}
          />
          <Input
            ref={resetInputRef}
            autoComplete='off'
            spellCheck={false}
            aria-label='确认 ID'
            placeholder={resetTarget?.id}
            value={resetInput}
            onChange={(e) => setResetInput(e.target.value)}
            onKeyDown={(event) => {
              if (consumeSubmitEnter(event)) submitReset()
            }}
          />
        </fieldset>
      </ConfirmDialog>
      {deletingVm && perms.remove ? (
        <VmDeleteDialog
          vm={deletingVm}
          vms={vms}
          returnFocusRef={actionReturnRef}
          showSlotCode
          onClose={() =>
            setDeleteTarget((current) =>
              current === deleteTarget ? null : current
            )
          }
        />
      ) : null}
      {deleteTarget?.gemini && perms.remove ? (
        <GeminiDeleteDialog
          key={deleteTarget.id}
          vm={deleteTarget}
          open
          onClose={() => setDeleteTarget(null)}
          onDeleted={() =>
            setDeleteTarget((current) =>
              current === deleteTarget ? null : current
            )
          }
          returnFocusRef={actionReturnRef}
        />
      ) : null}
      {batchAction && (
        <VmBatchDialog
          key={batchAction}
          action={batchAction}
          perms={batchPerms}
          returnFocusRef={batchTrigger}
          selectedVms={selectedVms}
          allNormalVms={vms}
          onOpenChange={(open) => {
            if (!open) setBatchAction(null)
          }}
          onFinished={(succeededIds, allSucceeded) => {
            if (!succeededIds.length) return
            if (allSucceeded) batchTrigger.current = batchExit.current
            const done = new Set(succeededIds)
            setSelectedIds((prev) => {
              const next = new Set<string>()
              for (const id of prev) {
                if (!done.has(id)) next.add(id)
              }
              return next
            })
          }}
        />
      )}
      {createOpen !== null && (
        <Suspense
          fallback={
            createOpen ? (
              <VmDialog
                title='创建槽位'
                description='正在加载创建表单…'
                open
                onOpenChange={setCreateOpen}
                returnFocusRef={createTriggerRef}
              >
                {null}
              </VmDialog>
            ) : null
          }
        >
          <CreateVmDialog
            open={createOpen}
            onOpenChange={setCreateOpen}
            returnFocusRef={createTriggerRef}
          />
        </Suspense>
      )}
    </VmWriteGuard>
  )

  return (
    <PageHeader title={VIEW_TITLES.vm} fluid extra={headerExtra}>
      {pageBody}
    </PageHeader>
  )
}

function SlotTargetHead({ target }: { target: Vm }) {
  return (
    <p className='flex min-w-0 items-center gap-1.5'>
      <SlotIdentity vm={target} compact showSlotCode />
      <span className='shrink-0 text-muted-foreground'>· {target.id}</span>
    </p>
  )
}
