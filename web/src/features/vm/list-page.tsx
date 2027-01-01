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
import { Link } from '@tanstack/react-router'
import { VIEW_TITLES } from '@/config/nav'
import { extensionForRole } from '@/extensions/registry'
import {
  ArrowDownWideNarrow,
  ArrowUpNarrowWide,
  CheckSquare,
  Hash,
  Import,
  Layers,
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
import { VmListSkeleton } from '@/features/vm/list-skeleton'
import {
  OnceOpened,
  VmActionsProvider,
} from '@/features/vm/vm-actions-provider'
import { canUseVmBatch } from '@/features/vm/vm-batch-selection'
import { vmPermsFor } from '@/features/vm/vm-perms'
import {
  readListPlatform,
  rememberListPlatform,
  type VmPlatform,
} from '@/features/vm/vm-platform'
import { VM_STATES, type VmZoneFilter } from '@/features/vm/vm-rack-model'
import {
  filterVms,
  useSortedVms,
  type VmKindFilter,
  type VmOrder,
  type VmSortKey,
} from '@/features/vm/vm-table'
import { VmWriteGuard } from '@/features/vm/vm-write-guard'
import { GeminiListNotice } from './gemini-list-notice'
import {
  listShortcut,
  readListViewState,
  rememberListView,
  trackListViewScroll,
  type ListViewFilters,
  type VmListMode,
} from './list-view-state'
import { SlotNumberNotice, SlotNumbers } from './slot-number'
import { useVmSlots, useVmSortRevision } from './use-vm-slots'
import { useVmBatch, VmBatchToolbar } from './vm-batch'
import { VmBriefList, type SlotExtraRender } from './vm-brief-list'
import { groupSlots } from './vm-brief-model'
import type { OpenSlot, SlotSection } from './vm-brief-parts'
import { VmColumnSettings } from './vm-column-settings'
import './vm-editorial.css'
import { renderVmListDialogs, useVmListDialogs } from './vm-list-dialogs'
import { VmKpiBand, VmPlatformTabs, VmPosture } from './vm-posture'
import { VM_SORTS } from './vm-sort-options'
import { colAllowed, colLabel, useTableColumns } from './vm-table-columns'
import {
  applyTreeMove,
  buildTree,
  TREE_GROUPS,
  treeIds,
  useTreePrefs,
  visibleTreeGroup,
  VM_THEMES,
  type TreeGroupBy,
  type TreeMove,
  type VmTheme,
} from './vm-tree-model'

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
export const SHOW_SLOT_CODE_STORAGE_KEY = 'kin.vm.show-slot-code'
const PIN_ATTENTION_STORAGE_KEY = 'kin.vm.pin-attention.v2'
export const DETAIL_MODE_STORAGE_KEY = 'kin.vm.detail-mode'

const MODES: [VmListMode, string][] = [
  ['brief', '简明巡检'],
  ['detail', '详细运维'],
]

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
  const {
    me,
    vmsQ,
    gemini,
    geminiInventory,
    geminiNeedsMaintenance,
    isAdmin,
    poolsReady,
    poolsFailed,
    readOnly,
    vms,
    slots,
    loaded: vmsLoaded,
  } = useVmSlots()
  const sortRevision = useVmSortRevision(vmsLoaded)
  const VmSummary = extensionForRole(me.data?.role)?.slots?.vmSummary
  const googleDenied = platform === 'gemini' && !isAdmin
  const kind: VmKindFilter = googleDenied ? 'all' : (platform ?? 'all')
  const [detail, setDetail] = useBoolFlag(DETAIL_MODE_STORAGE_KEY, false)
  const mode: VmListMode = detail ? 'detail' : 'brief'
  const [savedView] = useState(() => readListViewState(platform ?? 'all', mode))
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
  const tableOrder = useRef<VmOrder | null>(null)
  const [sort, setSort] = useState<VmSortKey>(savedView?.sort ?? 'slot')
  const [dir, setDir] = useState<'asc' | 'desc'>(savedView?.dir ?? 'asc')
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
  const [restoreY, setRestoreY] = useState(savedView?.scrollY ?? 0)
  const scrollRestored = useRef(false)
  const waitingForPools =
    isTree && prefs.groupBy === 'pool' && isAdmin && !poolsReady && !poolsFailed
  useEffect(() => {
    if (!vmsLoaded || waitingForPools || !cards || restoreY <= 0) return
    const frame = requestAnimationFrame(() => {
      if (scrollRestored.current) return
      scrollRestored.current = true
      window.scrollTo(0, restoreY)
    })
    return () => cancelAnimationFrame(frame)
  }, [vmsLoaded, waitingForPools, cards, restoreY])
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
    false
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
  const dialogs = useVmListDialogs()
  const { openCreate, openReset, openDelete } = dialogs
  const poolQueue = readOnly ? undefined : vmsQ.data?.pool_queue
  const canCreate =
    me.data?.role === 'admin' ||
    (me.data?.role === 'user' && (me.data.vm_create_quota || 0) > 0)
  const perms = useMemo(() => vmPermsFor(me.data?.role), [me.data?.role])
  const canBatch = canUseVmBatch(me.data?.role)
  const isAfoMode =
    me.data?.backend_mode === 'afo' || me.data?.afo_mode?.enabled === true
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
  const sorted = useSortedVms(slots, sort, dir, sortRevision, !cards)
  const supplierScoped = useMemo(
    () =>
      readOnly
        ? sorted
        : sorted.filter((vm) => matchesSupplierFilter(vm, supplierFilter)),
    [readOnly, sorted, supplierFilter]
  )
  const scoped = useMemo(
    () => filterVms(supplierScoped, '', 'all', kind),
    [supplierScoped, kind]
  )
  const list = useMemo(
    () => filterVms(supplierScoped, q, filter, kind),
    [supplierScoped, q, filter, kind]
  )
  const showGoogleFirst = kind === 'all' && list.some((vm) => vm.gemini)
  const hasList = showGoogleFirst || vmsQ.data !== undefined
  const listError = kind === 'gemini' ? null : vmsQ.error
  const slotById = useMemo(
    () => new Map(slots.map((vm) => [vm.id, vm])),
    [slots]
  )
  const groups = useMemo(
    () => (cards && !isTree ? groupSlots(list, pinAttention) : []),
    [cards, isTree, list, pinAttention]
  )
  const canGroupByNode =
    me.data != null && capabilitiesFor(me.data).revealNode === true
  const groupBy = visibleTreeGroup(prefs.groupBy, canGroupByNode, poolsReady)
  const treeOptions = useMemo(
    () => ({
      groupBy,
      manual: prefs.manual,
      order: prefs.order,
      branches: prefs.branches,
    }),
    [groupBy, prefs]
  )
  const tree = useMemo(
    () => (isTree ? buildTree(list, treeOptions, pinAttention) : []),
    [isTree, list, treeOptions, pinAttention]
  )
  const moveInTree = (move: TreeMove) =>
    setPrefs(
      applyTreeMove(buildTree(sorted, treeOptions, pinAttention), prefs, move)
    )
  const orderedVisibleIds = useMemo(
    () =>
      isTree
        ? treeIds(tree, prefs.collapsed)
        : cards
          ? groups.flatMap((group) => group.vms.map((vm) => vm.id))
          : pageIds,
    [isTree, tree, prefs.collapsed, cards, groups, pageIds]
  )
  const batch = useVmBatch({
    enabled: canBatch,
    slotById,
    visible: list,
    orderedIds: orderedVisibleIds,
  })
  const { selection: batchSelection, clear: clearSelection } = batch
  const changeRange = (apply: () => void) => {
    apply()
    setPage(1)
    clearSelection()
  }
  const changeFilter = (next: VmZoneFilter) =>
    changeRange(() => setFilter(next))
  const changeKind = (next: VmKindFilter) =>
    onPlatformChange?.(next === 'all' ? undefined : next)
  const platformRef = useRef(platform)
  useEffect(() => {
    if (platformRef.current === platform) return
    platformRef.current = platform
    setPage(1)
    setRestoreY(0)
    clearSelection()
  }, [platform, clearSelection])
  const isTable = !cards
  const manualOrder = isTree && prefs.manual
  const summary = VmSummary ? (
    <VmSummary vms={scoped} list={vmsQ.data} />
  ) : undefined
  const content = (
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
            <span title='各账号池里排队的请求数 / 单个池的排队上限（各池不同时取最大的）。只能等某个账号的请求，看该账号的「排队」'>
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
                  search={{ tab: undefined }}
                  aria-label='导入账号'
                >
                  <Import />
                  <span className='tx'>导入账号</span>
                </Link>
              </Button>
            ) : null}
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
      <SlotNumberNotice vms={slots} />
      <QueryGate
        loading={
          kind === 'gemini'
            ? gemini.isLoading
            : vmsQ.isLoading && !showGoogleFirst
        }
        error={hasList ? null : listError}
        staleError={hasList ? listError : null}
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
        <GeminiListNotice
          kind={kind}
          isAdmin={isAdmin}
          failed={gemini.isError}
          inventory={geminiInventory}
          needsMaintenance={Boolean(geminiNeedsMaintenance)}
        />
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
          {!isTree && isAdmin && canGroupByNode ? (
            <Button
              type='button'
              variant='outline'
              size='sm'
              disabled={!poolsReady}
              onClick={() => {
                setPrefs({ groupBy: 'pool' })
                changeTheme('tree')
              }}
            >
              <Layers aria-hidden />
              按分组池
            </Button>
          ) : null}
          {isAdmin && poolsFailed ? (
            <span role='status' className='text-sm text-muted-foreground'>
              {poolsReady
                ? '分组池刷新失败，显示上次结果'
                : '分组池加载失败，请刷新重试'}
            </span>
          ) : null}
          {isTree && canGroupByNode ? (
            <Select
              value={groupBy}
              onValueChange={(next) =>
                setPrefs({ groupBy: next as TreeGroupBy })
              }
            >
              <SelectTrigger size='sm' className='h-8 w-28' aria-label='分支'>
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                {TREE_GROUPS.filter(([key]) => key !== 'pool' || isAdmin).map(
                  ([key, label]) => (
                    <SelectItem
                      key={key}
                      value={key}
                      disabled={key === 'pool' && !poolsReady}
                    >
                      {label}
                    </SelectItem>
                  )
                )}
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
                aria-pressed={batch.on}
                onClick={batch.on ? batch.exit : batch.enter}
              >
                <CheckSquare />
                批量操作
              </Button>
            ) : null}
          </div>
        </search>
        <VmBatchToolbar
          batch={batch}
          visible={list}
          pageIds={isTable ? pageIds : undefined}
          role={me.data?.role}
        />
        <VmActionsProvider
          slots={slots}
          onReset={perms.admin ? openReset : undefined}
          onDelete={perms.remove ? openDelete : undefined}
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
                groupBy={treeOptions.groupBy}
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
                allVms={sorted}
                sortRevision={sortRevision}
                savedOrder={tableOrder}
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
      {readOnly
        ? null
        : renderVmListDialogs({ dialogs, batch, vms, showSlotCode })}
    </Main>
  )
  return (
    <SlotNumbers vms={list} query={q}>
      {content}
    </SlotNumbers>
  )
}
