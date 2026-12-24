import {
  Suspense,
  lazy,
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  type ReactNode,
} from 'react'
import { useQuery } from '@tanstack/react-query'
import { Link } from '@tanstack/react-router'
import { VIEW_TITLES } from '@/config/nav'
import { extensionForRole } from '@/extensions/registry'
import type { PoolBriefRef } from '@/types/panel-pools'
import type { Vm, VmProxySnap } from '@/types/panel-vm'
import {
  ArrowDownWideNarrow,
  ArrowUpNarrowWide,
  CheckSquare,
  Hash,
  Import,
  LayoutList,
  Network,
  Plus,
  Search,
  X,
} from 'lucide-react'
import { fmtAgo } from '@/lib/format'
import { cn } from '@/lib/utils'
import { useBoolFlag } from '@/hooks/use-bool-flag'
import { useIsMobile } from '@/hooks/use-mobile'
import { useNow } from '@/hooks/use-now'
import { Button } from '@/components/ui/button'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import { Input } from '@/components/ui/input'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { Skeleton } from '@/components/ui/skeleton'
import { Switch } from '@/components/ui/switch'
import { EmptyState } from '@/components/empty-state'
import { Main } from '@/components/layout/main'
import { QueryGate } from '@/components/query-gate'
import { SupplierFilterSelect } from '@/features/afo/supplier-filter'
import {
  buildSupplierFilterOptions,
  matchesSupplierFilter,
  type SupplierFilterValue,
} from '@/features/afo/types'
import { capabilitiesFor } from '@/features/auth/capabilities'
import { meQueryOptions } from '@/features/auth/queries'
import type { GeminiEnvironment } from '@/features/import/gemini-environments'
import {
  geminiInventoryOptions,
  geminiPayloadIssue,
} from '@/features/import/gemini-operations'
import { buildNodePoolsIndex } from '@/features/pools/node-pool-badges'
import { schedulerPoolsQueryOptions } from '@/features/pools/queries'
import { proxiesQueryOptions } from '@/features/proxies/queries'
import { GeminiMaintenanceLink } from '@/features/settings/gemini-maintenance-link'
import {
  buildProxyMap,
  geminiSlot,
  geminiSlotExpiryEpoch,
  hasGeminiPendingExpiry,
} from '@/features/vm/gemini-slot'
import { VmListSkeleton } from '@/features/vm/list-skeleton'
import { vmsListQueryOptions } from '@/features/vm/queries'
import { usePoolSeatStream } from '@/features/vm/use-pool-seat-stream'
import {
  OnceOpened,
  VmActionsProvider,
} from '@/features/vm/vm-actions-provider'
import { type VmBatchAction } from '@/features/vm/vm-batch-model'
import {
  batchActionPermissions,
  canUseVmBatch,
  toggleRangeSelection,
  type VmBatchSelection,
} from '@/features/vm/vm-batch-selection'
import { vmPermsFor } from '@/features/vm/vm-perms'
import {
  readListPlatform,
  rememberListPlatform,
  type VmPlatform,
} from '@/features/vm/vm-platform'
import { VM_STATES, type VmZoneFilter } from '@/features/vm/vm-rack-model'
import {
  filterVms,
  sortVms,
  type VmKindFilter,
  type VmSortKey,
} from '@/features/vm/vm-table'
import { useCloseGuard, VmWriteGuard } from '@/features/vm/vm-write-guard'
import {
  listShortcut,
  readListViewState,
  rememberListView,
  trackListViewScroll,
  type ListViewFilters,
  type VmListMode,
} from './list-view-state'
import { VmBriefList, type SlotExtraRender } from './vm-brief-list'
import { groupSlots } from './vm-brief-model'
import type { OpenSlot, SlotSection } from './vm-brief-parts'
import { VmColumnSettings } from './vm-column-settings'
import './vm-editorial.css'
import { VmKpiBand, VmPlatformTabs, VmPosture } from './vm-posture'
import { VM_SORTS } from './vm-sort-options'
import { colAllowed, colLabel, useTableColumns } from './vm-table-columns'
import {
  applyTreeMove,
  buildTree,
  TREE_GROUPS,
  treeIds,
  useTreePrefs,
  VM_THEMES,
  type TreeGroupBy,
  type TreeMove,
  type VmTheme,
} from './vm-tree-model'

const GeminiStartupStatus = lazy(() =>
  import('@/features/import/gemini-environments').then((m) => ({
    default: m.GeminiStartupStatus,
  }))
)

// 表格、抽屉和批量条用到时才下载，默认的简明巡检不等它们。
const VmTable = lazy(() =>
  import('./vm-list-table').then((m) => ({ default: m.VmTable }))
)
const VmTree = lazy(() =>
  import('./vm-tree').then((m) => ({ default: m.VmTree }))
)
const SlotExtra = lazy(() =>
  import('./vm-list-table').then((m) => ({ default: m.SlotExtra }))
)
const VmDrawer = lazy(() =>
  import('./vm-drawer').then((m) => ({ default: m.VmDrawer }))
)
const VmBatchBar = lazy(() =>
  import('@/features/vm/vm-batch-bar').then((m) => ({ default: m.VmBatchBar }))
)
const VmBatchDialog = lazy(() =>
  import('@/features/vm/vm-batch-dialog').then((m) => ({
    default: m.VmBatchDialog,
  }))
)

const VmResetDialog = lazy(() =>
  import('@/features/vm/vm-slot-dialogs').then((m) => ({
    default: m.VmResetDialog,
  }))
)
const VmDeleteDialog = lazy(() =>
  import('@/features/vm/vm-slot-dialogs').then((m) => ({
    default: m.VmDeleteDialog,
  }))
)

const LazyCreateVmBody = lazy(() =>
  import('@/features/vm/create-vm-dialog').then((m) => ({
    default: m.CreateVmBody,
  }))
)

export const SHOW_SLOT_CODE_STORAGE_KEY = 'kin.vm.show-slot-code'
const PIN_ATTENTION_STORAGE_KEY = 'kin.vm.pin-attention'
export const DETAIL_MODE_STORAGE_KEY = 'kin.vm.detail-mode'

const MODES: [VmListMode, string][] = [
  ['brief', '简明巡检'],
  ['detail', '详细运维'],
]

/** 排序下拉里的「自定义顺序」：方格树里拖出来的。 */
const MANUAL_SORT = 'manual'

const renderExtra: SlotExtraRender = (vm, now) => (
  <Suspense fallback={null}>
    <SlotExtra vm={vm} now={now} />
  </Suspense>
)

function SyncNote({ at }: { at: number }) {
  const now = useNow(1000)
  const seconds = Math.max(0, Math.floor((now - at) / 1000))
  return (
    <span className='sync'>
      {seconds < 2
        ? '刚刚'
        : seconds < 60
          ? `${seconds} 秒前`
          : fmtAgo(new Date(at).toISOString(), now)}
      同步
    </span>
  )
}

/** 工具栏上的「正在按这个条件看」，点一下就取消。 */
function ActiveChip({
  label,
  onClear,
  children,
}: {
  label: string
  onClear: () => void
  children: ReactNode
}) {
  return (
    <button
      type='button'
      className='ve-chip'
      aria-label={label}
      title={label}
      onClick={onClear}
    >
      <span className='ve-ell'>{children}</span>
      <X aria-hidden />
    </button>
  )
}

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

/** 虚拟机列表。选中哪个平台只看网址（`platform`），页面自己不另存一份。 */
export function VmListPage({
  platform,
  onPlatformChange,
}: {
  platform?: VmPlatform
  onPlatformChange?: (
    platform: VmPlatform | undefined,
    options?: { replace?: boolean }
  ) => void
}) {
  const me = useQuery(meQueryOptions())
  const vmsQ = useQuery(vmsListQueryOptions(5000))
  const isAdmin = me.data?.role === 'admin'
  // 与布局的 PanelCapabilitiesProvider 同源（同一份 `/me`）。
  const readOnly = me.data != null && capabilitiesFor(me.data).readOnly
  const VmSummary = extensionForRole(me.data?.role)?.slots?.vmSummary
  const gemini = useQuery({
    ...geminiInventoryOptions(),
    enabled: isAdmin,
  })
  const proxies = useQuery({ ...proxiesQueryOptions(), enabled: isAdmin })
  const schedulerPools = useQuery({
    ...schedulerPoolsQueryOptions(),
    enabled: isAdmin,
    retry: false,
  })
  usePoolSeatStream(true)
  // Google 只对管理员开放：普通账号打开带 gemini 的链接时看全部，并把网址改回来。
  const googleDenied = platform === 'gemini' && !isAdmin
  const kind: VmKindFilter = googleDenied ? 'all' : (platform ?? 'all')
  // 模式是个人偏好，刷新或新开标签页都沿用上次的。
  const [detail, setDetail] = useBoolFlag(DETAIL_MODE_STORAGE_KEY, false)
  const mode: VmListMode = detail ? 'detail' : 'brief'
  const [savedView] = useState(() => readListViewState(platform ?? 'all', mode))
  // 窄屏的详细运维也用卡片，表格放不下。
  const isMobile = useIsMobile()
  const [prefs, setPrefs] = useTreePrefs()
  const isTree = prefs.theme === 'tree'
  const cards = isTree || mode === 'brief' || isMobile
  const [q, setQ] = useState(savedView?.q ?? '')
  const [filter, setFilter] = useState<VmZoneFilter>(savedView?.filter ?? 'all')
  const [page, setPage] = useState(savedView?.page ?? 1)
  const [pageIds, setPageIds] = useState<string[]>([])
  const [supplierFilter, setSupplierFilter] = useState<SupplierFilterValue>(
    savedView?.supplierFilter ?? 'all'
  )
  const [tableSort, setTableSort] = useState(savedView?.tableSort ?? [])
  const [sort, setSort] = useState<VmSortKey>(savedView?.sort ?? 'slot')
  const [dir, setDir] = useState<'asc' | 'desc'>(savedView?.dir ?? 'asc')
  // 滚动位置由 trackListViewScroll 边滚边记，卸载时连同这些一起写。
  const currentView: ListViewFilters = {
    mode,
    q,
    filter,
    kind,
    supplierFilter,
    page,
    sort,
    dir,
    tableSort,
  }
  const viewRef = useRef(currentView)
  viewRef.current = currentView
  useEffect(() => trackListViewScroll(() => viewRef.current), [])
  // 刷新页面不会走卸载，所以选了什么当场就存。
  useEffect(
    () => rememberListView(viewRef.current),
    [mode, q, filter, kind, supplierFilter, page, sort, dir, tableSort]
  )
  const platformRestored = useRef(false)
  useEffect(() => {
    if (googleDenied) {
      if (me.data) onPlatformChange?.(undefined, { replace: true })
      return
    }
    // 打开时网址没写平台，就回到上次选的那个。
    if (!platformRestored.current) {
      platformRestored.current = true
      const saved = platform ? undefined : readListPlatform()
      if (saved && onPlatformChange) {
        onPlatformChange(saved, { replace: true })
        return
      }
    }
    rememberListPlatform(platform)
  }, [googleDenied, me.data, platform, onPlatformChange])
  // 回到本页时滚到离开前的位置。等列表拿到数据再滚（页面不够高会被夹掉），并且放到下一帧，
  // 让过路由器「跳转后回到顶部」的那一次。Gemini 页签的槽来自另一份清单，要一起等。
  const [restoreY, setRestoreY] = useState(savedView?.scrollY ?? 0)
  const scrollRestored = useRef(false)
  const vmsLoaded = vmsQ.data !== undefined && (!isAdmin || gemini.isFetched)
  useEffect(() => {
    // 详细表自己滚动，由 VmTable 恢复。
    if (!vmsLoaded || !cards || restoreY <= 0) return
    const frame = requestAnimationFrame(() => {
      if (scrollRestored.current) return
      scrollRestored.current = true
      window.scrollTo(0, restoreY)
    })
    return () => cancelAnimationFrame(frame)
  }, [vmsLoaded, cards, restoreY])
  useEffect(() => {
    if (typeof document !== 'undefined') {
      document.title = `${VIEW_TITLES.vm} · vm2api`
    }
  }, [])
  const [showSlotCode, setShowSlotCode] = useBoolFlag(
    SHOW_SLOT_CODE_STORAGE_KEY,
    true
  )
  const [pinAttention, setPinAttention] = useBoolFlag(
    PIN_ATTENTION_STORAGE_KEY,
    true
  )
  const columns = useTableColumns(kind)
  const [openSlot, setOpenSlot] = useState<{
    id: string
    section?: SlotSection
  } | null>(null)
  const handleOpen: OpenSlot = useCallback(
    (vm, section) => setOpenSlot({ id: vm.id, section }),
    []
  )
  /** 换模式只换排版：筛选、搜索、供应商和已选都留着，从第一页顶部看起。 */
  const changeMode = (next: VmListMode) => {
    if (next === mode) return
    setDetail(next === 'detail')
    setPage(1)
    setRestoreY(0)
    window.scrollTo(0, 0)
  }
  const changeTheme = (next: VmTheme) => {
    if (next === prefs.theme) return
    setPrefs({ theme: next })
    setPage(1)
    setRestoreY(0)
    window.scrollTo(0, 0)
  }
  const searchRef = useRef<HTMLInputElement>(null)
  const toggleModeRef = useRef(() => {})
  toggleModeRef.current = () =>
    changeMode(mode === 'brief' ? 'detail' : 'brief')
  const toggleThemeRef = useRef(() => {})
  toggleThemeRef.current = () => changeTheme(isTree ? 'list' : 'tree')
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      const action = listShortcut(e, document)
      if (!action) return
      e.preventDefault()
      if (action === 'mode') return toggleModeRef.current()
      if (action === 'theme') return toggleThemeRef.current()
      searchRef.current?.focus()
      searchRef.current?.select()
    }
    document.addEventListener('keydown', onKey)
    return () => document.removeEventListener('keydown', onKey)
  }, [])
  const [resetTarget, setResetTarget] = useState<Vm | null>(null)
  const [deleteTarget, setDeleteTarget] = useState<Vm | null>(null)
  const [createOpen, setCreateOpen] = useState(false)
  const createTriggerRef = useRef<HTMLElement | null>(null)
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
  const [batchAction, setBatchAction] = useState<VmBatchAction | null>(null)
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
  const poolsByNode = useMemo(
    () => buildNodePoolsIndex(isAdmin ? schedulerPools.data : undefined),
    [isAdmin, schedulerPools.data]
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
  const rawSlots = useMemo(() => {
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
      const proxy = environment.proxy_id
        ? proxyById.get(environment.proxy_id)
        : undefined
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
  const slotPoolsCacheRef = useRef<
    Map<string, { raw: Vm; pools: PoolBriefRef[] | undefined; out: Vm }>
  >(new Map())
  const slots = useMemo(() => {
    if (!poolsByNode.size) {
      slotPoolsCacheRef.current.clear()
      return rawSlots
    }
    const prevCache = slotPoolsCacheRef.current
    const nextCache = new Map<
      string,
      { raw: Vm; pools: PoolBriefRef[] | undefined; out: Vm }
    >()
    const next = rawSlots.map((slot) => {
      const pools = poolsByNode.get(slot.id)
      const cached = prevCache.get(slot.id)
      if (cached && cached.raw === slot && cached.pools === pools) {
        nextCache.set(slot.id, cached)
        return cached.out
      }
      const out = pools?.length ? { ...slot, pools } : slot
      nextCache.set(slot.id, { raw: slot, pools, out })
      return out
    })
    slotPoolsCacheRef.current = nextCache
    return next
  }, [rawSlots, poolsByNode])
  const poolQueue = readOnly ? undefined : vmsQ.data?.pool_queue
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
  // 从存储里恢复出来的供应商筛选，对应的供应商可能已经不在了（那批槽都删了）。下拉对
  // 不认识的值只会显示「全部供应商」，列表却是空的，所以直接退回「全部」。
  useEffect(() => {
    if (
      !vmsLoaded ||
      gemini.isError ||
      supplierFilter === 'all' ||
      supplierFilter === 'untagged'
    )
      return
    const known = buildSupplierFilterOptions(slots).options.some(
      (option) => option.id === supplierFilter
    )
    if (!known) setSupplierFilter('all')
  }, [vmsLoaded, gemini.isError, supplierFilter, slots])
  const supplierScoped = useMemo(
    () =>
      readOnly
        ? slots
        : slots.filter((vm) => matchesSupplierFilter(vm, supplierFilter)),
    [readOnly, slots, supplierFilter]
  )
  const scoped = useMemo(
    () => filterVms(supplierScoped, '', 'all', kind),
    [supplierScoped, kind]
  )
  const list = useMemo(
    () => sortVms(filterVms(supplierScoped, q, filter, kind), sort, dir),
    [supplierScoped, q, filter, kind, sort, dir]
  )
  // Google 清单独立加载。全部页已有可见账号时，也可以先显示这一批。
  const showGoogleFirst = kind === 'all' && list.some((vm) => vm.gemini)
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
  const groups = useMemo(
    () => (cards && !isTree ? groupSlots(list, pinAttention) : []),
    [cards, isTree, list, pinAttention]
  )
  // 看不到节点的账号只能按厂牌分。
  const canGroupByNode =
    me.data != null && capabilitiesFor(me.data).revealNode === true
  const treeOptions = useMemo(
    () => ({
      groupBy: canGroupByNode ? prefs.groupBy : ('platform' as const),
      manual: prefs.manual,
      order: prefs.order,
      branches: prefs.branches,
    }),
    [canGroupByNode, prefs]
  )
  const tree = useMemo(
    () => (isTree ? buildTree(list, treeOptions, pinAttention) : []),
    [isTree, list, treeOptions, pinAttention]
  )
  const moveInTree = (move: TreeMove) =>
    setPrefs(
      applyTreeMove(
        buildTree(sortVms(slots, sort, dir), treeOptions, pinAttention),
        prefs,
        move
      )
    )
  /** 屏幕上从上到下的顺序：Shift 连选和抽屉的上一台、下一台都按它走。 */
  const orderedVisibleIds = useMemo(
    () =>
      isTree
        ? treeIds(tree, prefs.collapsed)
        : cards
          ? groups.flatMap((group) => group.vms.map((vm) => vm.id))
          : pageIds,
    [isTree, tree, prefs.collapsed, cards, groups, pageIds]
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
  const clearSelection = useCallback(() => {
    setSelectedIds(new Set())
    setSelectAnchor(null)
  }, [])
  // 换平台、状态或供应商就是换了一批目标：回到第一页并清空已选，免得误伤看不见的槽位。
  const changeRange = (apply: () => void) => {
    apply()
    setPage(1)
    clearSelection()
  }
  const changeFilter = (next: VmZoneFilter) =>
    changeRange(() => setFilter(next))
  const changeKind = (next: VmKindFilter) =>
    onPlatformChange?.(next === 'all' ? undefined : next)
  // 平台跟着网址走，浏览器后退、前进也会换；首次进来不算，免得冲掉恢复出来的页码。
  const platformRef = useRef(platform)
  useEffect(() => {
    if (platformRef.current === platform) return
    platformRef.current = platform
    setPage(1)
    setRestoreY(0)
    clearSelection()
  }, [platform, clearSelection])
  const exitBatchMode = useCallback(() => {
    setBatchMode(false)
    clearSelection()
    setBatchAction(null)
  }, [clearSelection])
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
  const handleOpenReset = useCallback(
    (vm: Vm, trigger?: HTMLElement | null) => {
      actionReturnRef.current = trigger ?? null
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

  const closeCreate = useCloseGuard(setCreateOpen)
  const isTable = !cards
  const manualOrder = isTree && prefs.manual
  const summary = VmSummary ? (
    <VmSummary vms={scoped} list={vmsQ.data} />
  ) : undefined
  return (
    <Main
      fluid
      fixed={isTable}
      data-vm-mode={mode}
      className='vm-ed ve-page grow'
    >
      {readOnly ? null : <VmWriteGuard />}
      <header className='ve-head'>
        <h1>{VIEW_TITLES.vm}</h1>
        <div className='live'>
          {vmsQ.dataUpdatedAt ? <SyncNote at={vmsQ.dataUpdatedAt} /> : null}
          {poolQueue ? (
            <span title='还没落到任何 VM、在等 VM 空出会话占位的 Claude 请求数 / 允许排队数量（上限按全部排队请求计，含各 VM 上的排队）'>
              全局排队{' '}
              <b
                className={cn(
                  poolQueue.global_queue_depth > 0 &&
                    'text-[color:var(--status-warn)]'
                )}
              >
                {poolQueue.global_queue_depth}/{poolQueue.queue_max}
              </b>
            </span>
          ) : null}
        </div>
        <div className='mode'>
          <span aria-hidden className='hint'>
            <kbd>T</kbd> 主题 <kbd>V</kbd> 视图
          </span>
          <div
            role='group'
            aria-label='主题'
            aria-keyshortcuts='T'
            className='ve-seg'
          >
            {VM_THEMES.map(([key, label]) => {
              const Icon = key === 'tree' ? Network : LayoutList
              return (
                <button
                  key={key}
                  type='button'
                  data-vm-theme-option={key}
                  aria-pressed={prefs.theme === key}
                  onClick={() => changeTheme(key)}
                >
                  <Icon aria-hidden className='size-3.5' />
                  {label}
                </button>
              )
            })}
          </div>
          <div
            role='group'
            aria-label='视图模式'
            aria-keyshortcuts='V'
            className='ve-seg solid'
          >
            {MODES.map(([key, label]) => (
              <button
                key={key}
                type='button'
                data-vm-mode-option={key}
                aria-pressed={mode === key}
                onClick={() => changeMode(key)}
              >
                {label}
              </button>
            ))}
          </div>
        </div>
        {isAdmin || canCreate ? (
          <div className='acts'>
            {isAdmin ? (
              <Button asChild size='sm' variant='outline'>
                <Link
                  to='/import'
                  search={{ tab: 'gemini' }}
                  aria-label='导入 Gemini'
                >
                  <Import />
                  <span className='tx'>导入 Gemini</span>
                </Link>
              </Button>
            ) : null}
            {canCreate ? (
              <Button size='sm' aria-label='创建槽位' onClick={openCreate}>
                <Plus />
                <span className='tx'>创建槽位</span>
              </Button>
            ) : null}
          </div>
        ) : null}
      </header>
      <QueryGate
        loading={
          kind === 'gemini'
            ? gemini.isLoading
            : vmsQ.isLoading && !showGoogleFirst
        }
        error={kind === 'gemini' || showGoogleFirst ? null : vmsQ.error}
        staleError={showGoogleFirst ? vmsQ.error : null}
        isPlaceholderData={showGoogleFirst && vmsQ.isLoading}
        onRetry={() => void vmsQ.refetch()}
        skeleton={<VmListSkeleton />}
      >
        <VmPlatformTabs
          vms={supplierScoped}
          kind={kind}
          showGoogle={isAdmin}
          onChange={changeKind}
        />
        {isAdmin && kind === 'gemini' && gemini.isError ? (
          <div className='mt-3 space-y-1'>
            <p role='alert' className='text-sm text-destructive'>
              读取 Gemini 环境失败，可前往设置诊断宿主服务。
            </p>
            <GeminiMaintenanceLink />
          </div>
        ) : kind === 'gemini' && geminiInventory ? (
          <div className='mt-3'>
            <Suspense fallback={null}>
              <GeminiStartupStatus inventory={geminiInventory} />
            </Suspense>
          </div>
        ) : isAdmin && geminiNeedsMaintenance ? (
          <div className='mt-3'>
            <GeminiMaintenanceLink />
          </div>
        ) : null}
        {mode === 'brief' ? (
          <VmPosture
            vms={scoped}
            kind={kind}
            filter={filter}
            showGoogle={isAdmin}
            onFilter={changeFilter}
            onPlatform={changeKind}
            summary={summary}
          />
        ) : (
          <VmKpiBand
            vms={scoped}
            kind={kind}
            filter={filter}
            onFilter={changeFilter}
            // 只读视图不看整队合计，只留状态筛选。
            summary={summary ?? (readOnly ? null : undefined)}
          />
        )}
        <search aria-label='筛选槽位' className='ve-tool'>
          <div className='find'>
            <Search aria-hidden />
            <Input
              ref={searchRef}
              type='search'
              name='vm-filter'
              autoComplete='off'
              data-1p-ignore
              data-lpignore='true'
              data-bwignore
              aria-label='搜索槽位'
              aria-keyshortcuts='/'
              placeholder={
                readOnly
                  ? '搜索编号、邮箱、名称'
                  : '搜索编号、邮箱、供应商、代理'
              }
              value={q}
              onChange={(e) => {
                setQ(e.target.value)
                setPage(1)
              }}
              onKeyDown={(e) => {
                if (e.key !== 'Escape' || e.nativeEvent.isComposing) return
                e.preventDefault()
                setQ('')
                setPage(1)
                e.currentTarget.blur()
              }}
            />
            {q ? null : <kbd aria-hidden>/</kbd>}
          </div>
          {readOnly ? null : (
            <SupplierFilterSelect
              slots={slots}
              value={supplierFilter}
              onChange={(next) => changeRange(() => setSupplierFilter(next))}
              forceShow={isAfoMode}
            />
          )}
          {isTree && canGroupByNode ? (
            <Select
              value={prefs.groupBy}
              onValueChange={(next) =>
                setPrefs({ groupBy: next as TreeGroupBy })
              }
            >
              <SelectTrigger size='sm' className='h-8 w-28' aria-label='分支'>
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                {TREE_GROUPS.map(([key, label]) => (
                  <SelectItem key={key} value={key}>
                    {label}
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
          ) : null}
          {cards ? (
            <div className='flex items-center gap-1'>
              <Select
                value={manualOrder ? MANUAL_SORT : sort}
                onValueChange={(next) => {
                  if (next === MANUAL_SORT) return setPrefs({ manual: true })
                  if (prefs.manual) setPrefs({ manual: false })
                  setSort(next as VmSortKey)
                  setDir(
                    next === 'slot' ||
                      next === 'name' ||
                      next === 'status' ||
                      next === 'remain' ||
                      next === 'expiry'
                      ? 'asc'
                      : 'desc'
                  )
                }}
              >
                <SelectTrigger
                  size='sm'
                  className='h-8 w-44'
                  aria-label='组内排序'
                >
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  {isTree && prefs.order.length ? (
                    <SelectItem value={MANUAL_SORT}>自定义顺序</SelectItem>
                  ) : null}
                  {VM_SORTS.map(([key, label]) => (
                    <SelectItem key={key} value={key}>
                      {label}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
              <Button
                size='sm'
                variant='outline'
                disabled={manualOrder}
                title={dir === 'asc' ? '升序' : '降序'}
                aria-label={
                  dir === 'asc' ? '当前升序，切到降序' : '当前降序，切到升序'
                }
                onClick={() => setDir(dir === 'asc' ? 'desc' : 'asc')}
              >
                {dir === 'asc' ? (
                  <ArrowUpNarrowWide />
                ) : (
                  <ArrowDownWideNarrow />
                )}
              </Button>
            </div>
          ) : null}
          {/* 详细运维的 KPI 带已经标出当前状态；旧版留下的「可用」不在那排里，要在这里能取消。 */}
          {filter !== 'all' && (mode === 'brief' || filter === 'available') ? (
            <ActiveChip
              label='清除状态筛选'
              onClear={() => changeFilter('all')}
            >
              只看
              {filter === 'focus'
                ? '需关注'
                : filter === 'available'
                  ? '可用'
                  : VM_STATES[filter].label}
            </ActiveChip>
          ) : null}
          {isTable && tableSort.length ? (
            <ActiveChip label='清除排序' onClear={() => setTableSort([])}>
              按
              {tableSort
                .map(
                  ({ key, dir: by }) =>
                    `${key === 'name' ? '账号' : key === 'code' ? '编号' : colLabel(key, kind)}${by > 0 ? '升序' : '降序'}`
                )
                .join('、')}
            </ActiveChip>
          ) : null}
          <div className='opts'>
            {cards ? (
              <label className='pin'>
                <Switch
                  checked={pinAttention}
                  onCheckedChange={setPinAttention}
                />
                需关注置顶
              </label>
            ) : null}
            <Button
              type='button'
              size='sm'
              variant='outline'
              aria-pressed={showSlotCode}
              title={
                showSlotCode
                  ? '已显示槽位编号（如 vm-a-01 / g-01），点击隐藏'
                  : '已隐藏槽位编号，点击显示'
              }
              onClick={() => setShowSlotCode(!showSlotCode)}
            >
              <Hash />
              编号
            </Button>
            {isTable ? (
              <VmColumnSettings
                columns={columns.order
                  .filter((id) => colAllowed(id, readOnly))
                  .map((id) => ({ id, label: colLabel(id, kind) }))}
                order={columns.order}
                hidden={columns.hidden}
                onOrderChange={columns.setOrder}
                onHiddenChange={columns.setHidden}
                onReset={columns.changed ? columns.reset : undefined}
              />
            ) : null}
            {canBatch ? (
              <Button
                type='button'
                size='sm'
                variant='outline'
                aria-pressed={batchMode}
                onClick={() => {
                  if (batchMode) exitBatchMode()
                  else setBatchMode(true)
                }}
              >
                <CheckSquare />
                批量操作
              </Button>
            ) : null}
          </div>
        </search>
        {canBatch && batchMode ? (
          <Suspense fallback={null}>
            <VmBatchBar
              className='ve-batch'
              visibleVms={list}
              pageIds={isTable ? pageIds : undefined}
              selectedVms={selectedVms}
              hiddenSelectedCount={hiddenSelectedCount}
              perms={batchPerms}
              onSelectIds={(ids, how) => {
                if (how === 'replace') {
                  setSelectedIds(new Set(ids))
                  setSelectAnchor(null)
                  return
                }
                const allIn =
                  ids.length > 0 && ids.every((id) => liveSelectedIds.has(id))
                setSelectedIds((prev) => {
                  const next = new Set(prev)
                  for (const id of ids) {
                    if (allIn) next.delete(id)
                    else next.add(id)
                  }
                  return next
                })
              }}
              onClear={clearSelection}
              onTrigger={(nextAction) => setBatchAction(nextAction)}
              onExit={exitBatchMode}
            />
          </Suspense>
        ) : null}
        <VmActionsProvider
          slots={slots}
          onReset={perms.admin ? handleOpenReset : undefined}
          onDelete={perms.remove ? handleOpenDelete : undefined}
        >
          {!list.length ? (
            <VmListEmptyState
              hasSlots={slots.length > 0}
              canCreate={canCreate}
              onClearFilters={() =>
                changeRange(() => {
                  setQ('')
                  setFilter('all')
                  setSupplierFilter('all')
                  if (platform) changeKind('all')
                })
              }
              onCreate={openCreate}
            />
          ) : isTree ? (
            <Suspense fallback={<Skeleton className='h-96 w-full' />}>
              <VmTree
                tree={tree}
                node={treeOptions.groupBy === 'node'}
                detail={mode === 'detail'}
                showSlotCode={showSlotCode}
                collapsed={prefs.collapsed}
                openId={openSlot?.id ?? null}
                selection={batchSelection}
                onOpen={handleOpen}
                onCollapse={(key) =>
                  setPrefs(({ collapsed }) => ({
                    collapsed: collapsed.includes(key)
                      ? collapsed.filter((item) => item !== key)
                      : [...collapsed, key],
                  }))
                }
                onMove={moveInTree}
              />
            </Suspense>
          ) : isTable ? (
            <Suspense fallback={<Skeleton className='h-96 w-full' />}>
              <VmTable
                key={kind}
                vms={list}
                scope={kind}
                columns={columns}
                sort={tableSort}
                onSortChange={setTableSort}
                page={page}
                onPageChange={setPage}
                onPageIds={setPageIds}
                showSlotCode={showSlotCode}
                openId={openSlot?.id}
                selection={batchSelection}
                onOpen={handleOpen}
                initialScroll={vmsLoaded ? restoreY : 0}
              />
            </Suspense>
          ) : (
            <VmBriefList
              groups={groups}
              showSlotCode={showSlotCode}
              openId={openSlot?.id ?? null}
              selection={batchSelection}
              onOpen={handleOpen}
              extra={mode === 'detail' ? renderExtra : undefined}
            />
          )}
          <OnceOpened open={openSlot != null}>
            <VmDrawer
              vm={(openSlot && slotById.get(openSlot.id)) ?? null}
              section={openSlot?.section}
              order={orderedVisibleIds}
              onOpen={(id, section) => setOpenSlot({ id, section })}
              onClose={() => setOpenSlot(null)}
            />
          </OnceOpened>
        </VmActionsProvider>
      </QueryGate>
      {readOnly ? null : (
        <>
          <OnceOpened open={!!resetTarget}>
            <VmResetDialog
              target={resetTarget}
              showSlotCode={showSlotCode}
              returnFocusRef={actionReturnRef}
              onClose={() => setResetTarget(null)}
            />
          </OnceOpened>
          <OnceOpened open={!!deleteTarget}>
            <VmDeleteDialog
              target={deleteTarget}
              vms={vms}
              showSlotCode={showSlotCode}
              returnFocusRef={actionReturnRef}
              onClose={() => setDeleteTarget(null)}
            />
          </OnceOpened>
          {batchAction ? (
            <Suspense fallback={null}>
              <VmBatchDialog
                action={batchAction}
                selectedVms={selectedVms}
                allNormalVms={vms}
                onOpenChange={(open) => {
                  if (!open) setBatchAction(null)
                }}
                onFinished={(succeededIds) => {
                  if (!succeededIds.length) return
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
            </Suspense>
          ) : null}
          <Dialog open={createOpen} onOpenChange={closeCreate}>
            <DialogContent
              className='max-h-[90vh] overflow-y-auto sm:max-w-2xl'
              onCloseAutoFocus={(e) => {
                if (!createTriggerRef.current) return
                e.preventDefault()
                createTriggerRef.current.focus()
              }}
            >
              <DialogHeader>
                <DialogTitle>创建槽位</DialogTitle>
                <DialogDescription>
                  只建槽。完整导入请用「导入」页。
                </DialogDescription>
              </DialogHeader>
              {createOpen ? (
                <Suspense
                  fallback={
                    <p
                      role='status'
                      className='py-6 text-center text-sm text-muted-foreground'
                    >
                      加载中…
                    </p>
                  }
                >
                  <LazyCreateVmBody onDone={() => setCreateOpen(false)} />
                </Suspense>
              ) : null}
            </DialogContent>
          </Dialog>
        </>
      )}
    </Main>
  )
}
