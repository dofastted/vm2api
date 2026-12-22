import {
  Suspense,
  lazy,
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
} from 'react'
import { useQuery } from '@tanstack/react-query'
import { Link } from '@tanstack/react-router'
import { VIEW_TITLES } from '@/config/nav'
import type { PoolBriefRef } from '@/types/panel-pools'
import type { Vm, VmProxySnap } from '@/types/panel-vm'
import {
  ArrowDownWideNarrow,
  ArrowUpNarrowWide,
  CheckSquare,
  Hash,
  LayoutGrid,
  List,
  Palette,
} from 'lucide-react'
import { cn } from '@/lib/utils'
import { useBoolFlag } from '@/hooks/use-bool-flag'
import { useNow } from '@/hooks/use-now'
import { VirtualScrollerContext } from '@/hooks/virtual-layout'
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
import { Separator } from '@/components/ui/separator'
import { Skeleton } from '@/components/ui/skeleton'
import { EmptyState } from '@/components/empty-state'
import { Main } from '@/components/layout/main'
import { PageHeader } from '@/components/page-header'
import { QueryGate } from '@/components/query-gate'
import { SupplierFilterSelect } from '@/features/afo/supplier-filter'
import {
  buildSupplierFilterOptions,
  matchesSupplierFilter,
  type SupplierFilterValue,
} from '@/features/afo/types'
import { meQueryOptions } from '@/features/auth/queries'
import { isReadOnlyRole, isViewerRole } from '@/features/auth/read-only'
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
import { VmOverview } from '@/features/vm/vm-overview'
import {
  readVmPageTheme,
  VM_PAGE_THEMES,
  writeVmPageTheme,
  type VmPageTheme,
} from '@/features/vm/vm-page-theme'
import { vmPermsFor } from '@/features/vm/vm-perms'
import {
  PLATFORM_LABELS,
  rememberListPlatform,
  type VmPlatform,
} from '@/features/vm/vm-platform'
import {
  platformEntryId,
  VmPlatformSections,
} from '@/features/vm/vm-platform-sections'
import type { RackSize } from '@/features/vm/vm-rack-blade'
import {
  buildRacks,
  ZONES,
  zoneCounts,
  type VmZoneFilter,
} from '@/features/vm/vm-rack-model'
import {
  filterVms,
  KindFilterChips,
  matchesKind,
  sortVms,
  type VmKindFilter,
  type VmSortKey,
} from '@/features/vm/vm-table'
import { useCloseGuard, VmWriteGuard } from '@/features/vm/vm-write-guard'
import {
  readListViewState,
  trackListViewScroll,
  type ListViewFilters,
} from './list-view-state'
import { VM_SORTS } from './vm-sort-options'

const GeminiStartupStatus = lazy(() =>
  import('@/features/import/gemini-environments').then((m) => ({
    default: m.GeminiStartupStatus,
  }))
)

// 三种视图只下载当前用到的那一种。
const VmRack = lazy(() =>
  import('@/features/vm/vm-rack').then((m) => ({ default: m.VmRack }))
)
const VmTable = lazy(() =>
  import('@/features/vm/vm-list-table').then((m) => ({ default: m.VmTable }))
)
const VmHeatmapMatrix = lazy(() =>
  import('@/features/vm/vm-heatmap-matrix').then((m) => ({
    default: m.VmHeatmapMatrix,
  }))
)
const VmOpsSummaryStrip = lazy(() =>
  import('@/features/vm/vm-list-table').then((m) => ({
    default: m.VmOpsSummaryStrip,
  }))
)
const FleetPulse = lazy(() =>
  import('@/features/vm/fleet-pulse').then((m) => ({ default: m.FleetPulse }))
)
const VmBatchBar = lazy(() =>
  import('@/features/vm/vm-batch-bar').then((m) => ({ default: m.VmBatchBar }))
)
const Slider = lazy(() =>
  import('@/components/ui/slider').then((m) => ({ default: m.Slider }))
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

const SIZES: [RackSize, string, string][] = [
  ['s', '小', '小卡：一屏看全队'],
  ['m', '中', '中卡：日常巡检'],
  ['l', '大', '大卡：逐台核对'],
]

const LS_VIEW = 'vm-list-view'
const LS_SIZE = 'vm-rack-size'
const LS_ZOOM = 'vm-list-zoom'
export const SHOW_SLOT_CODE_STORAGE_KEY = 'kin.vm.show-slot-code'
const ZOOM_MIN = 100
const ZOOM_MAX = 200

function readZoom(): number {
  try {
    const n = Number(localStorage.getItem(LS_ZOOM))
    if (Number.isInteger(n) && n >= ZOOM_MIN && n <= ZOOM_MAX) return n
  } catch {
    // 隐私模式读不到时用 100%。
  }
  return ZOOM_MIN
}

function readPref<T extends string>(
  key: string,
  allowed: readonly T[],
  fallback: T
): T {
  try {
    const v = localStorage.getItem(key)
    return allowed.includes(v as T) ? (v as T) : fallback
  } catch {
    return fallback
  }
}

function writePref(key: string, value: string) {
  try {
    localStorage.setItem(key, value)
  } catch {
    // 隐私模式 / 配额满：本次会话内仍按内存状态生效。
  }
}

export function VmThemeSwitch({
  theme,
  onChange,
}: {
  theme: VmPageTheme
  onChange: (next: VmPageTheme) => void
}) {
  return (
    <div
      role='group'
      aria-label='VM 页面主题风格'
      data-vm-theme-switch
      className='inline-flex items-center gap-0.5 rounded-lg border border-border/70 bg-muted/70 p-0.5'
    >
      <Palette
        className='ms-1.5 me-0.5 size-3.5 shrink-0 text-muted-foreground'
        aria-hidden
      />
      {VM_PAGE_THEMES.map((item) => (
        <button
          key={item.key}
          type='button'
          title={item.title}
          aria-pressed={theme === item.key}
          data-vm-theme-option={item.key}
          onClick={() => onChange(item.key)}
          className={cn(
            'h-7 rounded-md px-2 text-xs font-medium transition-colors',
            theme === item.key
              ? 'bg-card text-foreground shadow-[0_1px_2px_oklch(0_0_0/12%),0_0_0_1px_var(--border)]'
              : 'text-muted-foreground hover:text-foreground'
          )}
        >
          {item.label}
        </button>
      ))}
    </div>
  )
}

function OpsZoneFilterStrip({
  vms,
  filter,
  onFilter,
}: {
  vms: Vm[]
  filter: VmZoneFilter
  onFilter: (next: VmZoneFilter) => void
}) {
  const counts = useMemo(() => zoneCounts(vms), [vms])
  const activeZones = ZONES.filter((z) => counts[z.key] > 0)
  return (
    <div
      role='group'
      aria-label='按状态分区筛选'
      className='flex flex-wrap items-center gap-1.5 text-xs'
    >
      <button
        type='button'
        aria-pressed={filter === 'all'}
        onClick={() => onFilter('all')}
        className={cn(
          'inline-flex h-6 items-center gap-1 rounded-[5px] border px-2 font-medium transition-colors',
          filter === 'all'
            ? 'border-foreground bg-foreground text-background'
            : 'border-border bg-card text-muted-foreground hover:bg-muted hover:text-foreground'
        )}
      >
        <span>全部</span>
        <span className='font-mono tabular-nums'>{vms.length}</span>
      </button>
      {activeZones.map((z) => (
        <button
          key={z.key}
          type='button'
          title={z.hint}
          aria-pressed={filter === z.key}
          onClick={() => onFilter(filter === z.key ? 'all' : z.key)}
          className={cn(
            'inline-flex h-6 items-center gap-1.5 rounded-[5px] border px-2 font-medium transition-colors',
            filter === z.key
              ? 'border-foreground bg-foreground text-background'
              : 'border-border bg-card text-muted-foreground hover:bg-muted hover:text-foreground'
          )}
        >
          <span
            aria-hidden
            className='size-1.5 rounded-full'
            style={{ backgroundColor: z.color }}
          />
          <span>{z.label}</span>
          <span className='font-mono tabular-nums'>{counts[z.key]}</span>
        </button>
      ))}
    </div>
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

/**
 * 虚拟机列表。不传 `scope` 是 `/vm` 页面：看板、平台分区和全部槽位。
 * 传 `scope` 是平台大弹窗里的那一份：同一套列表，只剩该平台的槽位；
 * 轮询和实时推送由底下的页面负责，这里只读同一份缓存。
 */
export function VmListPage({
  scope,
  scroller,
  openPlatform,
  onOpenPlatform,
}: {
  scope?: VmPlatform
  scroller?: HTMLElement
  openPlatform?: VmPlatform
  onOpenPlatform?: (platform: VmPlatform | undefined) => void
}) {
  const me = useQuery(meQueryOptions())
  const vmsQ = useQuery(vmsListQueryOptions(scope ? undefined : 5000))
  const isAdmin = me.data?.role === 'admin'
  const viewer = isViewerRole(me.data?.role)
  const readOnly = isReadOnlyRole(me.data?.role)
  const showGoogle = isAdmin || viewer
  const gemini = useQuery({
    ...geminiInventoryOptions(),
    enabled: showGoogle,
    ...(scope ? { refetchInterval: false as const } : {}),
  })
  const proxies = useQuery({ ...proxiesQueryOptions(), enabled: isAdmin })
  const schedulerPools = useQuery({
    ...schedulerPoolsQueryOptions(),
    enabled: isAdmin,
    retry: false,
  })
  usePoolSeatStream(!scope && (viewer || !readOnly))
  const [savedView] = useState(() => readListViewState(scope))
  const [q, setQ] = useState(savedView?.q ?? '')
  const [filter, setFilter] = useState<VmZoneFilter>(savedView?.filter ?? 'all')
  const [kindFilter, setKind] = useState<VmKindFilter>(savedView?.kind ?? 'all')
  const kind =
    scope ?? (kindFilter === 'gemini' && !showGoogle ? 'all' : kindFilter)
  const [page, setPage] = useState(savedView?.page ?? 1)
  const [pageIds, setPageIds] = useState<string[]>([])
  const [supplierFilter, setSupplierFilter] = useState<SupplierFilterValue>(
    savedView?.supplierFilter ?? 'all'
  )
  const [tableSort, setTableSort] = useState(savedView?.tableSort)
  const [sort, setSort] = useState<VmSortKey>(savedView?.sort ?? 'slot')
  const [dir, setDir] = useState<'asc' | 'desc'>(savedView?.dir ?? 'asc')
  // 卸载时整体写一次，而不是每改一项写一次；滚动位置由 trackListViewScroll 边滚边记。
  const currentView: ListViewFilters = {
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
  useEffect(
    () => trackListViewScroll(() => viewRef.current, scope, scroller),
    [scope, scroller]
  )
  useEffect(() => {
    if (!scope) rememberListPlatform(openPlatform)
  }, [scope, openPlatform])
  // 回到本页时滚到离开前的位置。等列表拿到数据再滚（页面不够高会被夹掉），并且放到下一帧，
  // 让过路由器「跳转后回到顶部」的那一次。Gemini 页签的槽来自另一份清单，要一起等。
  const scrollRestored = useRef(false)
  const vmsLoaded = vmsQ.data !== undefined && (!showGoogle || gemini.isFetched)
  useEffect(() => {
    const saved = savedView
    if (!vmsLoaded || !saved || saved.scrollY <= 0) return
    const frame = requestAnimationFrame(() => {
      if (scrollRestored.current) return
      scrollRestored.current = true
      ;(scroller ?? window).scrollTo(0, saved.scrollY)
    })
    return () => cancelAnimationFrame(frame)
  }, [vmsLoaded, savedView, scroller])
  const [vmTheme, setVmThemeState] = useState<VmPageTheme>(() =>
    readVmPageTheme()
  )
  useEffect(() => {
    if (typeof document !== 'undefined') {
      document.title = `${VIEW_TITLES.vm} · vm2api`
    }
  }, [])
  const setVmTheme = (next: VmPageTheme) => {
    setVmThemeState(next)
    writeVmPageTheme(next)
    // 方案 3（热力卡片矩阵）默认落点为矩阵视图，切入后立即可见微卡热力矩阵，用户可再切回表格。
    if (next === 'ops') setView('grid')
  }
  const [view, setViewState] = useState(() =>
    readPref(LS_VIEW, ['grid', 'list'] as const, 'grid')
  )
  const [size, setSizeState] = useState(() =>
    readPref(LS_SIZE, ['s', 'm', 'l'] as const, 'l')
  )
  const [zoom, setZoomState] = useState(readZoom)
  const [showSlotCode, setShowSlotCode] = useBoolFlag(
    SHOW_SLOT_CODE_STORAGE_KEY,
    true
  )
  const setView = (next: 'grid' | 'list') => {
    setViewState(next)
    writePref(LS_VIEW, next)
  }
  const setSize = (next: RackSize) => {
    setSizeState(next)
    writePref(LS_SIZE, next)
  }
  const setZoom = (next: number) => {
    const value = Math.min(ZOOM_MAX, Math.max(ZOOM_MIN, Math.round(next)))
    setZoomState(value)
    try {
      localStorage.setItem(LS_ZOOM, String(value))
    } catch {
      // 写不进去只影响下次打开。
    }
  }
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
  const geminiInventory = showGoogle ? gemini.data : undefined
  const needsInventory =
    viewer && (kind === 'gemini' || (kind === 'all' && !vms.length))
  const geminiNeedsMaintenance =
    gemini.isError ||
    (geminiInventory &&
      (!geminiInventory.available ||
        !!geminiPayloadIssue(geminiInventory) ||
        !!geminiInventory.oauth_runtime_issue))
  const proxyById = useMemo(
    () => buildProxyMap(isAdmin ? proxies.data?.proxies : undefined),
    [isAdmin, proxies.data?.proxies]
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
  const slotPoolsCacheRef = useRef<
    Map<string, { raw: Vm; pools: PoolBriefRef[] | undefined; out: Vm }>
  >(new Map())
  const allSlots = useMemo(() => {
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
  const slots = useMemo(
    () => (scope ? allSlots.filter((vm) => matchesKind(vm, scope)) : allSlots),
    [allSlots, scope]
  )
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
  const isOpsTheme = vmTheme === 'ops'
  const orderedVisibleIds = useMemo(() => {
    if (view === 'list') return pageIds
    if (isOpsTheme) return list.map((vm) => vm.id)
    return buildRacks(list, filter).flatMap((rack) =>
      rack.zones.flatMap((z) => z.vms.map((vm) => vm.id))
    )
  }, [list, view, filter, isOpsTheme, pageIds])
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
      <VmThemeSwitch theme={vmTheme} onChange={setVmTheme} />
      {isAdmin ? (
        <Button asChild size={isOpsTheme ? 'sm' : 'default'} variant='outline'>
          <Link to='/import' search={{ tab: 'gemini' }}>
            导入 Gemini
          </Link>
        </Button>
      ) : null}
      {isAdmin && kind !== 'gemini' && geminiNeedsMaintenance ? (
        <GeminiMaintenanceLink />
      ) : null}
      {canCreate ? (
        <Button size={isOpsTheme ? 'sm' : 'default'} onClick={openCreate}>
          创建
        </Button>
      ) : null}
    </div>
  )

  const closeCreate = useCloseGuard(setCreateOpen)
  const pageBody = (
    <>
      {scope || readOnly ? null : <VmWriteGuard />}
      <QueryGate
        loading={
          vmsQ.isLoading || (!vmsQ.error && needsInventory && gemini.isLoading)
        }
        error={vmsQ.error || (needsInventory && !gemini.data && gemini.error)}
        staleError={needsInventory && gemini.data ? gemini.error : undefined}
        onRetry={() => {
          void vmsQ.refetch()
          if (showGoogle) void gemini.refetch()
        }}
        skeleton={<VmListSkeleton />}
      >
        {viewer && kind === 'all' && !needsInventory && gemini.isError && (
          <p role='alert' className='mb-2 text-sm text-destructive'>
            {gemini.data
              ? 'Google 清单刷新失败，显示上次结果。'
              : '读取 Gemini 槽位失败，下面只列出其余槽位。'}
            <Button variant='link' onClick={() => void gemini.refetch()}>
              重试
            </Button>
          </p>
        )}
        {isAdmin && kind === 'gemini' && gemini.isError ? (
          <div className='mb-3 space-y-1'>
            <p role='alert' className='text-sm text-destructive'>
              读取 Gemini 环境失败，可前往设置诊断宿主服务。
            </p>
            <GeminiMaintenanceLink />
          </div>
        ) : isAdmin && kind === 'gemini' && geminiInventory ? (
          <div className='mb-3'>
            <Suspense fallback={null}>
              <GeminiStartupStatus inventory={geminiInventory} />
            </Suspense>
          </div>
        ) : null}
        {!scope ? (
          <div className='@container/vms mb-4 space-y-3'>
            <VmOverview
              vms={scoped}
              filter={filter}
              onFilter={changeFilter}
              viewerUsage={
                readOnly ? (vmsQ.data?.viewer_usage ?? null) : undefined
              }
            />
            <VmPlatformSections
              vms={slots}
              showGoogle={showGoogle}
              onOpen={(platform) => onOpenPlatform?.(platform)}
            />
          </div>
        ) : readOnly ? (
          <OpsZoneFilterStrip
            vms={scoped}
            filter={filter}
            onFilter={changeFilter}
          />
        ) : isOpsTheme ? (
          <div className='mb-3 space-y-2'>
            <Suspense fallback={null}>
              <VmOpsSummaryStrip vms={list} showSlotCode={showSlotCode} />
            </Suspense>
            <OpsZoneFilterStrip
              vms={scoped}
              filter={filter}
              onFilter={changeFilter}
            />
          </div>
        ) : (
          <Suspense fallback={<Skeleton className='mb-3 h-28 w-full' />}>
            <FleetPulse
              className='mb-3'
              vms={scoped}
              filter={filter}
              onFilter={changeFilter}
            />
          </Suspense>
        )}
        <search
          aria-label='筛选与视图工具栏'
          className={cn(
            'flex flex-wrap items-center gap-2',
            isOpsTheme ? 'mb-2.5' : 'mb-4'
          )}
        >
          {scope ? null : (
            <>
              <KindFilterChips
                vms={slots}
                kind={kind}
                onChange={(next) => changeRange(() => setKind(next))}
                showGemini={showGoogle}
              />
              <Separator
                orientation='vertical'
                className='mx-1 hidden h-5 sm:block'
              />
            </>
          )}
          <Input
            className='h-8 w-full basis-full sm:w-64 sm:basis-auto'
            type='search'
            name='vm-filter'
            autoComplete='off'
            data-1p-ignore
            data-lpignore='true'
            data-bwignore
            aria-label='搜索槽位'
            placeholder={
              readOnly
                ? '搜索编号 / 邮箱 / 名称'
                : '搜索编号 / 邮箱 / 名称 / 供应商 / 代理'
            }
            value={q}
            onChange={(e) => {
              setQ(e.target.value)
              setPage(1)
            }}
          />
          {!readOnly && (
            <SupplierFilterSelect
              slots={slots}
              value={supplierFilter}
              onChange={(next) => changeRange(() => setSupplierFilter(next))}
              forceShow={isAfoMode}
            />
          )}
          <div className='flex flex-wrap items-center gap-1.5 sm:ms-auto sm:gap-2'>
            {canBatch ? (
              <>
                <Button
                  type='button'
                  size='sm'
                  variant={batchMode ? 'default' : 'outline'}
                  aria-pressed={batchMode}
                  className='gap-1.5'
                  onClick={() => {
                    if (batchMode) exitBatchMode()
                    else setBatchMode(true)
                  }}
                >
                  <CheckSquare />
                  批量操作
                </Button>
                <Separator
                  orientation='vertical'
                  className='mx-0.5 hidden h-5 sm:block'
                />
              </>
            ) : null}
            <Button
              type='button'
              size='sm'
              variant={showSlotCode ? 'default' : 'outline'}
              aria-pressed={showSlotCode}
              title={
                showSlotCode
                  ? '已显示槽位编号（如 vm-a-01 / g-01），点击隐藏'
                  : '已隐藏槽位编号，点击显示'
              }
              className='gap-1.5'
              onClick={() => setShowSlotCode(!showSlotCode)}
            >
              <Hash />
              槽位编号
            </Button>
            {!(isOpsTheme && view === 'grid') ? (
              <>
                <Separator
                  orientation='vertical'
                  className='mx-0.5 hidden h-5 sm:block'
                />
                <span className='text-xs text-muted-foreground'>排序</span>
                <Select
                  value={sort}
                  onValueChange={(next) => {
                    setSort(next as VmSortKey)
                    setDir(
                      next === 'slot' ||
                        next === 'name' ||
                        next === 'status' ||
                        next === 'expiry'
                        ? 'asc'
                        : 'desc'
                    )
                  }}
                >
                  <SelectTrigger
                    size='sm'
                    className='w-28'
                    aria-label='排序字段'
                  >
                    <SelectValue />
                  </SelectTrigger>
                  <SelectContent align='end'>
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
              </>
            ) : null}
            <Separator
              orientation='vertical'
              className='mx-1 hidden h-5 sm:block'
            />
            {view === 'grid' && !isOpsTheme ? (
              <div
                role='group'
                aria-label='卡片大小'
                className='inline-flex gap-0.5 rounded-lg bg-muted p-0.5'
              >
                {SIZES.map(([key, label, title]) => (
                  <button
                    key={key}
                    type='button'
                    title={title}
                    aria-pressed={size === key}
                    onClick={() => setSize(key)}
                    className={cn(
                      'h-7 min-w-8 rounded-md px-2 text-xs font-medium text-muted-foreground transition-colors hover:text-foreground',
                      size === key &&
                        'bg-card text-foreground shadow-[0_1px_2px_oklch(0_0_0/12%),0_0_0_1px_var(--border)]'
                    )}
                  >
                    {label}
                  </button>
                ))}
              </div>
            ) : null}
            {view === 'list' ? (
              <div className='hidden items-center gap-2 md:flex'>
                <span className='text-xs text-muted-foreground'>放大</span>
                <Suspense fallback={<span className='w-28' />}>
                  <Slider
                    className='w-28'
                    min={ZOOM_MIN}
                    max={ZOOM_MAX}
                    step={10}
                    value={[zoom]}
                    aria-label='列表放大'
                    onValueChange={(next) => setZoom(next[0] ?? ZOOM_MIN)}
                  />
                </Suspense>
                <span className='w-10 text-right font-mono text-xs text-muted-foreground tabular-nums'>
                  {zoom}%
                </span>
              </div>
            ) : null}
            {isOpsTheme ? (
              <div
                role='group'
                aria-label='热力矩阵视图切换'
                data-vm-heat-view-switch
                className='inline-flex overflow-hidden rounded-[5px] border border-border'
              >
                <button
                  type='button'
                  aria-pressed={view === 'grid'}
                  onClick={() => setView('grid')}
                  className={cn(
                    'inline-flex h-7 items-center gap-1.5 px-2.5 text-xs font-medium transition-colors',
                    view === 'grid'
                      ? 'bg-foreground text-background'
                      : 'bg-transparent text-muted-foreground hover:bg-muted hover:text-foreground'
                  )}
                >
                  <LayoutGrid className='size-3.5' />
                  矩阵
                </button>
                <button
                  type='button'
                  aria-pressed={view === 'list'}
                  onClick={() => setView('list')}
                  className={cn(
                    'inline-flex h-7 items-center gap-1.5 border-l border-border px-2.5 text-xs font-medium transition-colors',
                    view === 'list'
                      ? 'bg-foreground text-background'
                      : 'bg-transparent text-muted-foreground hover:bg-muted hover:text-foreground'
                  )}
                >
                  <List className='size-3.5' />
                  表格
                </button>
              </div>
            ) : (
              <>
                <Button
                  size='sm'
                  variant={view === 'list' ? 'default' : 'outline'}
                  aria-pressed={view === 'list'}
                  aria-label='列表视图'
                  title='列表'
                  onClick={() => setView('list')}
                >
                  <List />
                </Button>
                <Button
                  size='sm'
                  variant={view === 'grid' ? 'default' : 'outline'}
                  aria-pressed={view === 'grid'}
                  aria-label='网格视图'
                  title='网格'
                  onClick={() => setView('grid')}
                >
                  <LayoutGrid />
                </Button>
              </>
            )}
          </div>
        </search>
        {canBatch && batchMode ? (
          <Suspense fallback={null}>
            <VmBatchBar
              visibleVms={list}
              pageIds={view === 'list' ? pageIds : undefined}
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
          <Suspense fallback={<Skeleton className='h-96 w-full' />}>
            {list.length ? (
              view === 'grid' ? (
                isOpsTheme ? (
                  <VmHeatmapMatrix
                    vms={list}
                    showSlotCode={showSlotCode}
                    selection={batchSelection}
                  />
                ) : (
                  <VmRack
                    vms={list}
                    filter={filter}
                    size={size}
                    showSlotCode={showSlotCode}
                    theme={vmTheme}
                    selection={batchSelection}
                    onCreate={canCreate ? openCreate : undefined}
                  />
                )
              ) : (
                <VmTable
                  key={kind}
                  vms={list}
                  colScope={kind}
                  page={page}
                  onPageChange={setPage}
                  onPageIds={setPageIds}
                  initialSort={tableSort}
                  onSortChange={setTableSort}
                  zoom={zoom}
                  showSlotCode={showSlotCode}
                  theme={vmTheme}
                  hideSummary={readOnly || (isOpsTheme && !!scope)}
                  selection={batchSelection}
                />
              )
            ) : (
              <VmListEmptyState
                hasSlots={slots.length > 0}
                canCreate={canCreate}
                onClearFilters={() =>
                  changeRange(() => {
                    setQ('')
                    setFilter('all')
                    setKind('all')
                    setSupplierFilter('all')
                  })
                }
                onCreate={openCreate}
              />
            )}
          </Suspense>
        </VmActionsProvider>
      </QueryGate>
      {!readOnly && (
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
    </>
  )

  if (scope) return pageBody

  const platformDialog = (
    <VmPlatformDialog
      platform={
        openPlatform === 'gemini' && !showGoogle ? undefined : openPlatform
      }
      vms={slots}
      theme={vmTheme}
      onClose={() => onOpenPlatform?.(undefined)}
    />
  )

  if (isOpsTheme) {
    return (
      <Main
        fluid
        data-vm-theme='ops'
        className='vm-theme-ops bg-background text-foreground'
      >
        <header className='mb-2.5 flex min-h-[42px] flex-wrap items-center justify-between gap-2 border-b border-[color:var(--hairline)] pb-2'>
          <div className='flex min-w-0 items-baseline gap-2.5'>
            <h1 className='text-[15px] font-semibold tracking-[-0.01em] break-words'>
              {VIEW_TITLES.vm}
            </h1>
            <span className='hidden text-xs text-muted-foreground sm:inline'>
              热力卡片矩阵
            </span>
          </div>
          {headerExtra}
        </header>
        {pageBody}
        {platformDialog}
      </Main>
    )
  }

  return (
    <PageHeader
      title={VIEW_TITLES.vm}
      description='槽位和账号用量。按服务器分机架、按状态分区；未探测的额度不会冒充可用。'
      fluid
      extra={headerExtra}
    >
      {pageBody}
      {platformDialog}
    </PageHeader>
  )
}

/** 单个平台的大弹窗：桌面近全屏，窄屏铺满，自带滚动区。 */
function VmPlatformDialog({
  platform,
  vms,
  theme,
  onClose,
}: {
  platform: VmPlatform | undefined
  vms: Vm[]
  theme: VmPageTheme
  onClose: () => void
}) {
  const [scroller, setScroller] = useState<HTMLDivElement | null>(null)
  return (
    <Dialog open={!!platform} onOpenChange={(open) => !open && onClose()}>
      {platform ? (
        <DialogContent
          aria-describedby={undefined}
          data-vm-theme={theme === 'ops' ? 'ops' : undefined}
          className={cn(
            'flex h-dvh max-h-none w-screen max-w-none flex-col gap-0 overflow-hidden rounded-none p-0 sm:h-[94dvh] sm:w-[96vw] sm:max-w-none sm:rounded-lg',
            theme === 'ops' && 'vm-theme-ops bg-background text-foreground'
          )}
          onOpenAutoFocus={(e) => {
            // 落在弹窗本身，读屏先念标题；默认会跳进第一个筛选框。
            e.preventDefault()
            ;(e.currentTarget as HTMLElement).focus()
          }}
          onCloseAutoFocus={(e) => {
            e.preventDefault()
            document.getElementById(platformEntryId(platform))?.focus()
          }}
        >
          <DialogHeader className='shrink-0 border-b px-4 py-3 pe-12 text-start sm:px-6'>
            <DialogTitle className='text-base'>
              {PLATFORM_LABELS[platform]}
              <span className='ms-2 text-sm font-normal text-muted-foreground tabular-nums'>
                {vms.filter((vm) => matchesKind(vm, platform)).length} 个槽位
              </span>
            </DialogTitle>
          </DialogHeader>
          <div
            ref={setScroller}
            className='min-h-0 flex-1 overflow-y-auto overscroll-contain'
          >
            <div className='p-3 sm:px-6 sm:py-4'>
              {scroller ? (
                <VirtualScrollerContext value={scroller}>
                  <VmListPage
                    key={platform}
                    scope={platform}
                    scroller={scroller}
                  />
                </VirtualScrollerContext>
              ) : null}
            </div>
          </div>
        </DialogContent>
      ) : null}
    </Dialog>
  )
}
