import {
  Suspense,
  lazy,
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  type ComponentProps,
} from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { getRouteApi } from '@tanstack/react-router'
import { VIEW_DESCRIPTIONS, VIEW_TITLES } from '@/config/nav'
import type { ErrorCollection } from '@/types/panel-logs'
import { ChevronDown, Download, Expand, Filter, RefreshCw } from 'lucide-react'
import { toast } from 'sonner'
import { ApiError, api, panelFetch } from '@/lib/api'
import {
  ERROR_CLASS_IDS,
  ERROR_CLASS_META,
  resolveMutedClasses,
  writeMutedClasses,
} from '@/lib/log-mute'
import { opsSince } from '@/lib/ops-window'
import { cn } from '@/lib/utils'
import { useIsMobile } from '@/hooks/use-mobile'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import {
  Collapsible,
  CollapsibleContent,
  CollapsibleTrigger,
} from '@/components/ui/collapsible'
import { Skeleton } from '@/components/ui/skeleton'
import { Switch } from '@/components/ui/switch'
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from '@/components/ui/tooltip'
import { PageHeader } from '@/components/page-header'
import { TableSkeleton } from '@/components/page-skeletons'
import { usePanelCapabilities } from '@/features/auth/capabilities'
import { meQueryOptions } from '@/features/auth/queries'
import { routingQueryOptions } from '@/features/settings/queries'
import { ActiveSessionsList } from './active-sessions-list'
import {
  DEFAULT_HIDDEN_COLUMNS,
  readHiddenColumns,
  writeHiddenColumns,
  type LogsTableColumn,
} from './column-visibility'
import { ColumnVisibilityDropdown } from './column-visibility-dropdown'
import { ErrorCollectionPanel } from './error-collection-panel'
import type { ExportOptions } from './export-dialog'
import { exportQuery } from './export-query'
import { UsageLogsFilters } from './filters/usage-logs-filters'
import type { LiveMergeMeta } from './live-merge'
import { LiveStatusBadge } from './live-status-badge'
import {
  isNonModifierKey,
  resolveRestoreFocusOnDetailClose,
  type InputModality,
} from './log-detail/focus-restore'
import type { DetailState } from './log-detail/log-detail-dialog'
import {
  LogsAppearanceControls,
  LogsAppearancePopover,
} from './logs-appearance-popover'
import {
  DEFAULT_LOGS_APPEARANCE,
  getLogsRowHeights,
  loadColumnWidths,
  loadLogsAppearance,
  saveColumnWidths,
  saveLogsAppearance,
  type LogsAppearancePrefs,
  type LogsColumnId,
  type LogsColumnWidths,
} from './logs-display-prefs'
import {
  USAGE_LOGS_BATCH_QUERY_KEY,
  logStatsQueryOptions,
  refreshUsageLogsQueries,
} from './queries'
import {
  activeFilterCount,
  filtersToApi,
  filtersToSearch,
  searchToFilters,
  type LogsFilterState,
} from './search'
import { UsageLogsStatsPanel } from './usage-logs-stats-panel'
import { useLiveUsageLogs } from './use-live-usage-logs'
import {
  VirtualizedLogsTable,
  type LiveAnimationBus,
  type OpenDetail,
} from './virtualized-logs-table'

const LogDetailDialog = lazy(() =>
  import('./log-detail/log-detail-dialog').then((m) => ({
    default: m.LogDetailDialog,
  }))
)
const ExportDialog = lazy(() =>
  import('./export-dialog').then((m) => ({
    default: m.ExportDialog,
  }))
)
const LogsFullscreen = lazy(() =>
  import('./logs-fullscreen').then((m) => ({
    default: m.LogsFullscreen,
  }))
)

const MobileLogs = lazy(() =>
  import('@/features/mobile/logs-page').then((m) => ({
    default: m.MobileLogs,
  }))
)

const route = getRouteApi('/_authenticated/logs')

const LAZY_FALLBACK = (
  <div
    role='status'
    aria-busy='true'
    aria-label='正在加载弹窗'
    className='pointer-events-none fixed inset-0 z-[90] flex items-center justify-center p-4'
  >
    <div className='w-full max-w-lg space-y-3 rounded-xl border border-border bg-card p-5 shadow-lg'>
      <Skeleton className='h-5 w-40' />
      <Skeleton className='h-4 w-64' />
      <Skeleton className='h-36 w-full' />
    </div>
  </div>
)

function ToolbarIconButton({
  ref,
  label,
  disabled,
  onClick,
  children,
}: {
  ref?: React.Ref<HTMLButtonElement>
  label: string
  disabled?: boolean
  onClick: () => void
  children: React.ReactNode
}) {
  return (
    <Tooltip>
      <TooltipTrigger asChild>
        <Button
          ref={ref}
          variant='ghost'
          size='icon'
          onClick={onClick}
          disabled={disabled}
          className='h-8 w-8'
          aria-label={label}
        >
          {children}
        </Button>
      </TooltipTrigger>
      <TooltipContent>{label}</TooltipContent>
    </Tooltip>
  )
}

export function LogsPage() {
  const qc = useQueryClient()
  const isMobile = useIsMobile()
  const navigate = route.useNavigate()
  const search = route.useSearch()
  const me = useQuery(meQueryOptions())
  const role = me.data?.role
  const isAdmin = role === 'admin' || role === 'super'
  const { canExport } = usePanelCapabilities()
  // 提交时读最新能力：弹窗打开后能力被撤销，已经拿到的提交函数也会被拦下。
  const canExportRef = useRef(canExport)
  canExportRef.current = canExport
  const user = me.data?.user ?? ''

  const filters = useMemo(() => searchToFilters(search), [search])
  const errorClass =
    filters.errorClass && ERROR_CLASS_IDS.includes(filters.errorClass)
      ? filters.errorClass
      : ''

  const [isFilterOpen, setIsFilterOpen] = useState(
    () => activeFilterCount(filters) > 0
  )
  const [filterOpened, setFilterOpened] = useState(isFilterOpen)
  if (isFilterOpen && !filterOpened) setFilterOpened(true)
  const handleFilterOpenChange = useCallback((next: boolean) => {
    setIsFilterOpen(next)
    if (next) setFilterOpened(true)
  }, [])
  const [isAutoRefresh, setIsAutoRefresh] = useState(true)
  const [isRefreshing, setIsRefreshing] = useState(false)
  const [isFullscreen, setIsFullscreen] = useState(false)
  const [fullscreenOpened, setFullscreenOpened] = useState(false)
  if (isFullscreen && !fullscreenOpened) setFullscreenOpened(true)
  const fullscreenTriggerRef = useRef<HTMLButtonElement>(null)
  const [exportOpen, setExportOpen] = useState(false)
  // 导出能力被撤销（`/me` 刷新后角色变了）时，已经打开的导出弹窗立即收起；
  // 能力之后恢复也不会自己再弹出来。
  if (exportOpen && !canExport) setExportOpen(false)
  const [exportOpened, setExportOpened] = useState(false)
  if (exportOpen && !exportOpened) setExportOpened(true)
  const [detail, setDetail] = useState<DetailState | null>(null)
  const [detailOpened, setDetailOpened] = useState(false)
  if (detail && !detailOpened) setDetailOpened(true)
  const [mutedOverride, setMutedOverride] = useState<string[] | null>(null)
  const [hiddenColumns, setHiddenColumns] = useState<LogsTableColumn[]>(
    () => DEFAULT_HIDDEN_COLUMNS
  )
  const [columnWidths, setColumnWidths] = useState<LogsColumnWidths>(() =>
    user ? loadColumnWidths(user) : {}
  )
  const [appearance, setAppearance] = useState<LogsAppearancePrefs>(() =>
    user ? loadLogsAppearance(user) : DEFAULT_LOGS_APPEARANCE
  )
  useEffect(() => {
    if (user) {
      setHiddenColumns(readHiddenColumns(user))
      setColumnWidths(loadColumnWidths(user))
      setAppearance(loadLogsAppearance(user))
    }
  }, [user])

  const handleColumnWidthChange = useCallback(
    (col: LogsColumnId, width: number) => {
      setColumnWidths((prev) => {
        const next: LogsColumnWidths = { ...prev, [col]: width }
        if (user) saveColumnWidths(user, next)
        return next
      })
    },
    [user]
  )

  const handleResetColumnWidth = useCallback(
    (col: LogsColumnId) => {
      setColumnWidths((prev) => {
        if (!(col in prev)) return prev
        const next: LogsColumnWidths = { ...prev }
        delete next[col]
        if (user) saveColumnWidths(user, next)
        return next
      })
    },
    [user]
  )

  const handleResetAllColumnWidths = useCallback(() => {
    setColumnWidths({})
    if (user) saveColumnWidths(user, {})
  }, [user])

  const handleAppearanceChange = useCallback(
    (next: LogsAppearancePrefs) => {
      setAppearance(next)
      if (user) saveLogsAppearance(user, next)
    },
    [user]
  )

  const hasCustomWidths = Object.keys(columnWidths).length > 0

  // 屏蔽集来自 stats 响应而非 `GET /routing`：后者只对 admin 放行。
  const since = opsSince('1h')
  const stats = useQuery(logStatsQueryOptions(since))
  const serverMutedClasses = stats.data?.muted_error_classes
  const muted = useMemo(
    () => mutedOverride ?? resolveMutedClasses(serverMutedClasses),
    [mutedOverride, serverMutedClasses]
  )
  const errorCollection = stats.data?.window?.error_collection as
    ErrorCollection | undefined

  const isArchiveTier = filters.tier === 'archive'
  const apiFilters = useMemo(
    () => filtersToApi(filters, muted),
    [filters, muted]
  )
  const filterCount = activeFilterCount(filters)

  // 页面级共享实时日志流：主表与全屏共用同一条 SSE 连接与同一 queryKey。
  const [mainScrollEl, setMainScrollEl] = useState<HTMLDivElement | null>(null)
  const [fullscreenScrollEl, setFullscreenScrollEl] =
    useState<HTMLDivElement | null>(null)
  const activeScrollEl = isFullscreen ? fullscreenScrollEl : mainScrollEl
  const activeScrollRef = useRef<HTMLDivElement | null>(null)
  activeScrollRef.current = activeScrollEl
  const [mainSnapshotReady, setMainSnapshotReady] = useState(false)
  const [fullscreenSnapshotReady, setFullscreenSnapshotReady] = useState(false)
  const [mainFetching, setMainFetching] = useState(false)
  const [fullscreenFetching, setFullscreenFetching] = useState(false)
  const snapshotReady = isFullscreen
    ? fullscreenSnapshotReady || mainSnapshotReady
    : mainSnapshotReady
  const listFetching = isFullscreen ? fullscreenFetching : mainFetching
  const rowHeights = getLogsRowHeights(appearance.fontSize)
  const activeRowHeight = isMobile ? rowHeights.mobile : rowHeights.desktop
  const animationListenersRef = useRef<Set<(meta: LiveMergeMeta) => void>>(
    new Set()
  )
  const liveAnimationBus = useMemo<LiveAnimationBus>(
    () => ({
      subscribe: (listener) => {
        animationListenersRef.current.add(listener)
        return () => {
          animationListenersRef.current.delete(listener)
        }
      },
    }),
    []
  )
  const handleRowsApplied = useCallback((meta: LiveMergeMeta) => {
    for (const listener of animationListenersRef.current) {
      listener(meta)
    }
  }, [])
  const batchQueryKey = useMemo(
    () => [...USAGE_LOGS_BATCH_QUERY_KEY, apiFilters] as const,
    [apiFilters]
  )
  const filtersRef = useRef(filters)
  filtersRef.current = filters
  const mutedRef = useRef(muted)
  mutedRef.current = muted
  const errorClassRef = useRef(errorClass)
  errorClassRef.current = errorClass
  const roleRef = useRef(role)
  roleRef.current = role

  const live = useLiveUsageLogs({
    filters: apiFilters,
    enabled: !isArchiveTier && (isAutoRefresh || isFullscreen),
    snapshotReady,
    isFetching: listFetching,
    queryKey: batchQueryKey,
    scrollRef: activeScrollRef,
    scrollElement: activeScrollEl,
    rowHeight: activeRowHeight,
    isMobile,
    detailOpen: detail !== null,
    onRowsApplied: handleRowsApplied,
  })
  const liveStatusRaw = live.status
  const liveSetPaused = live.setPaused
  const toggleLivePause = useCallback(() => {
    liveSetPaused(liveStatusRaw !== 'paused')
  }, [liveStatusRaw, liveSetPaused])

  const applyFilters = useCallback(
    (next: LogsFilterState) => {
      void navigate({ search: filtersToSearch(next) })
    },
    [navigate]
  )

  const handleClearFilters = useCallback(() => {
    void navigate({ search: {} })
  }, [navigate])

  const handleSelectSession = useCallback(
    (sessionId: string) => {
      applyFilters({ ...filtersRef.current, sessionId })
      setIsFilterOpen(true)
    },
    [applyFilters]
  )

  const handleSelectErrorClass = useCallback(
    (id: string) => {
      applyFilters({
        ...filtersRef.current,
        errorClass: id === errorClassRef.current ? undefined : id,
      })
    },
    [applyFilters]
  )

  const handleSelectVm = useCallback(
    (vmId: string) => {
      applyFilters({ ...filtersRef.current, vmId })
      setIsFilterOpen(true)
    },
    [applyFilters]
  )

  const handleHiddenColumnsChange = useCallback(
    (next: LogsTableColumn[]) => {
      setHiddenColumns(next)
      if (user) writeHiddenColumns(user, next)
    },
    [user]
  )

  const saveMuted = useMutation({
    mutationFn: (next: string[]) =>
      api('/api/panel/routing', {
        method: 'PUT',
        body: JSON.stringify({ logging: { muted_error_classes: next } }),
      }),
    onSuccess: () => {
      toast.success('屏蔽设置已保存')
      void qc.invalidateQueries({ queryKey: routingQueryOptions().queryKey })
    },
    onError: (error: Error) => toast.error(error.message || '保存失败'),
  })
  const saveMutedMutateRef = useRef(saveMuted.mutate)
  saveMutedMutateRef.current = saveMuted.mutate

  const handleToggleMute = useCallback(
    (id: string) => {
      const currentMuted = mutedRef.current
      const willMute = !currentMuted.includes(id)
      const next = willMute
        ? [...currentMuted, id]
        : currentMuted.filter((m) => m !== id)
      setMutedOverride(next)
      writeMutedClasses(next)
      // 屏蔽当前正在下钻的类时，钻取会与屏蔽态自相矛盾 —— 退回全部类。
      if (willMute && errorClassRef.current === id)
        applyFilters({ ...filtersRef.current, errorClass: undefined })
      // 非 admin 只存本地，不触发 PUT（后端 ACL 只放行 GET）。
      if (roleRef.current === 'admin') saveMutedMutateRef.current(next)
      void refreshUsageLogsQueries(qc)
    },
    [applyFilters, qc]
  )

  async function handleRefresh() {
    setIsRefreshing(true)
    await Promise.all([
      refreshUsageLogsQueries(qc),
      qc.invalidateQueries({ queryKey: logStatsQueryOptions(since).queryKey }),
    ])
    setTimeout(() => setIsRefreshing(false), 500)
  }

  const exitFullscreen = useCallback(() => {
    setIsFullscreen(false)
    if (document.fullscreenElement) {
      void document.exitFullscreen().catch(() => {})
    }
  }, [])

  async function enterFullscreen() {
    setIsFullscreen(true)
    // 原生全屏被拒绝也没关系：覆盖层照样铺满视口。
    try {
      await document.documentElement.requestFullscreen()
    } catch {
      /* noop */
    }
  }

  // 浏览器 ESC 退出原生全屏时同步收掉覆盖层。
  useEffect(() => {
    if (!isFullscreen) return
    const onChange = () => {
      if (!document.fullscreenElement) setIsFullscreen(false)
    }
    document.addEventListener('fullscreenchange', onChange)
    return () => document.removeEventListener('fullscreenchange', onChange)
  }, [isFullscreen])

  const lastInputModalityRef = useRef<InputModality | null>(null)

  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      if (isNonModifierKey(event.key)) {
        lastInputModalityRef.current = 'keyboard'
      }
    }
    const onPointerInput = () => {
      lastInputModalityRef.current = 'pointer'
    }
    const onResetModality = () => {
      lastInputModalityRef.current = null
    }
    const onVisibilityChange = () => {
      if (
        typeof document !== 'undefined' &&
        document.visibilityState === 'hidden'
      ) {
        lastInputModalityRef.current = null
      }
    }
    if (typeof document !== 'undefined') {
      document.addEventListener('keydown', onKeyDown, true)
      document.addEventListener('pointerdown', onPointerInput, true)
      document.addEventListener('mousedown', onPointerInput, true)
      document.addEventListener('touchstart', onPointerInput, true)
      document.addEventListener('visibilitychange', onVisibilityChange)
    }
    if (typeof window !== 'undefined') {
      window.addEventListener('blur', onResetModality)
    }
    return () => {
      if (typeof document !== 'undefined') {
        document.removeEventListener('keydown', onKeyDown, true)
        document.removeEventListener('pointerdown', onPointerInput, true)
        document.removeEventListener('mousedown', onPointerInput, true)
        document.removeEventListener('touchstart', onPointerInput, true)
        document.removeEventListener('visibilitychange', onVisibilityChange)
      }
      if (typeof window !== 'undefined') {
        window.removeEventListener('blur', onResetModality)
      }
    }
  }, [])

  const openDetail: OpenDetail = useCallback((row, opts) => {
    const activeEl =
      typeof document !== 'undefined' &&
      document.activeElement &&
      typeof (document.activeElement as HTMLElement).focus === 'function'
        ? (document.activeElement as HTMLElement)
        : null
    const triggerEl = opts?.triggerEl ?? activeEl
    const restoreFocusOnClose = resolveRestoreFocusOnDetailClose({
      event: opts?.event,
      lastInputModality: lastInputModalityRef.current,
      target: triggerEl,
    })
    const fallbackFocusEl =
      (triggerEl?.closest?.(
        '[data-logs-focus-anchor]'
      ) as HTMLElement | null) ??
      (activeScrollRef.current?.closest?.(
        '[data-logs-focus-anchor]'
      ) as HTMLElement | null) ??
      null
    setDetail({
      row,
      tab: opts?.tab,
      chainIndex: opts?.chainIndex,
      scrollToRedirect: opts?.scrollToRedirect,
      restoreFocusOnClose,
      returnFocusEl: triggerEl,
      secondaryReturnFocusEl: opts?.secondaryReturnFocusEl ?? null,
      fallbackFocusEl,
    })
  }, [])

  async function handleExport(opts: ExportOptions) {
    // 弹窗打开后能力才被撤销时，提交也不能发出导出请求。
    if (!canExportRef.current) {
      setExportOpen(false)
      toast.error('当前账号没有导出权限')
      throw new Error('当前账号没有导出权限')
    }
    try {
      const qs = exportQuery(opts, filters, muted)
      const res = await panelFetch(`/api/panel/request-logs/export?${qs}`)
      if (!res.ok) throw new ApiError('导出失败', res.status)
      // 只有受信 Origin 能读到这三个头；其余跨域场景为 null，下方按缺失处理。
      const count = Number(res.headers.get('x-kin-export-count') ?? NaN)
      const total = Number(res.headers.get('x-kin-export-total') ?? NaN)
      const truncated = res.headers.get('x-kin-export-truncated') === '1'
      const blob = await res.blob()
      const url = URL.createObjectURL(blob)
      const a = document.createElement('a')
      a.href = url
      a.download = `vm2api-logs-${new Date().toISOString().slice(0, 19).replace(/[:T]/g, '')}.${opts.format}`
      a.click()
      URL.revokeObjectURL(url)
      if (truncated && Number.isFinite(count) && Number.isFinite(total)) {
        toast.success(
          `已下载 ${count} 条，共匹配 ${total} 条，超过 ${opts.limit} 已截断`
        )
      } else if (Number.isFinite(count)) {
        toast.success(`已下载 ${count} 条`)
      } else {
        toast.success('已下载')
      }
    } catch (error) {
      toast.error(error instanceof Error ? error.message : '导出失败')
      throw error
    }
  }

  const currentSummary = [
    filters.statusCode != null
      ? `状态码 ${filters.statusCode}`
      : filters.excludeStatus200
        ? '仅非 2xx'
        : '全部状态',
    filters.failedOnly ? '所有失败（含流式 200）' : null,
    errorClass
      ? `错误类 ${ERROR_CLASS_META[errorClass]?.label || errorClass}`
      : null,
    !errorClass && muted.length ? `不含 ${muted.length} 个已屏蔽类` : null,
    filters.model ? `模型 ${filters.model}` : null,
    filters.sessionId ? `会话 ${filters.sessionId}` : null,
    filters.endpoint ? `端点 ${filters.endpoint}` : null,
    filters.q ? `关键词 ${filters.q}` : null,
    filterCount > 0 ? `共 ${filterCount} 项筛选` : null,
  ]
    .filter(Boolean)
    .join(' · ')

  const sessions = (
    <ActiveSessionsList
      maxHeight='200px'
      autoRefreshEnabled={!isFullscreen && isAutoRefresh}
      onSelectSession={handleSelectSession}
    />
  )
  const errors =
    stats.isError && !stats.data ? (
      <div
        role='alert'
        data-slot='log-stats-error'
        className='flex flex-wrap items-center gap-2 text-sm text-destructive'
      >
        <span>错误统计加载失败</span>
        <Button
          type='button'
          size='sm'
          variant='outline'
          className='max-md:min-h-11'
          onClick={() => void stats.refetch()}
        >
          重试
        </Button>
      </div>
    ) : errorCollection ? (
      <ErrorCollectionPanel
        collection={errorCollection}
        muted={muted}
        activeClass={errorClass}
        onToggleMute={handleToggleMute}
        onSelectClass={handleSelectErrorClass}
        onSelectVm={isAdmin ? handleSelectVm : undefined}
      />
    ) : null
  const renderTable = (
    extra?: Pick<
      ComponentProps<typeof VirtualizedLogsTable>,
      'card' | 'inFlightOnly' | 'bodyClassName'
    >
  ) => (
    <VirtualizedLogsTable
      filters={apiFilters}
      autoRefreshEnabled={!isArchiveTier && !isFullscreen && isAutoRefresh}
      hiddenColumns={hiddenColumns}
      columnWidths={columnWidths}
      onColumnWidthChange={handleColumnWidthChange}
      onResetColumnWidth={handleResetColumnWidth}
      appearance={appearance}
      onOpenDetail={openDetail}
      liveStatus={!isArchiveTier && isAutoRefresh ? live.status : undefined}
      liveActive={!isArchiveTier && live.liveActive}
      livePollingFallback={
        !isArchiveTier && isAutoRefresh ? live.pollingFallback : undefined
      }
      livePendingCount={isArchiveTier ? 0 : live.pendingCount}
      liveScrolledPastHalfRow={isArchiveTier ? false : live.scrolledPastHalfRow}
      livePaginationError={live.paginationError}
      onLiveFlush={live.flush}
      onRetryLogs={live.retryLogs}
      onScrollElementChange={setMainScrollEl}
      onSnapshotReadyChange={setMainSnapshotReady}
      onFetchingChange={setMainFetching}
      liveAnimationBus={liveAnimationBus}
      onClearFilters={handleClearFilters}
      {...extra}
    />
  )
  const dialogs = (
    <>
      {detailOpened ? (
        <Suspense fallback={LAZY_FALLBACK}>
          <LogDetailDialog state={detail} onClose={() => setDetail(null)} />
        </Suspense>
      ) : null}
      {exportOpened && canExport ? (
        <Suspense fallback={LAZY_FALLBACK}>
          <ExportDialog
            open={exportOpen}
            onOpenChange={setExportOpen}
            currentSummary={currentSummary}
            currentErrorClass={errorClass}
            onExport={handleExport}
          />
        </Suspense>
      ) : null}
      {fullscreenOpened ? (
        <Suspense fallback={LAZY_FALLBACK}>
          <LogsFullscreen
            open={isFullscreen}
            returnFocusRef={fullscreenTriggerRef}
            title={VIEW_TITLES.logs}
            filters={apiFilters}
            columnWidths={columnWidths}
            onColumnWidthChange={handleColumnWidthChange}
            onResetColumnWidth={handleResetColumnWidth}
            hasCustomWidths={hasCustomWidths}
            onResetAllColumnWidths={handleResetAllColumnWidths}
            appearance={appearance}
            onAppearanceChange={handleAppearanceChange}
            onOpenDetail={openDetail}
            onExit={exitFullscreen}
            liveStatus={live.status}
            liveBursting={live.bursting}
            livePauseReason={live.pauseReason}
            liveActive={live.liveActive}
            livePollingFallback={live.pollingFallback}
            livePendingCount={live.pendingCount}
            liveScrolledPastHalfRow={live.scrolledPastHalfRow}
            livePaginationError={live.paginationError}
            onLiveFlush={live.flush}
            onRetryLogs={live.retryLogs}
            onToggleLivePause={toggleLivePause}
            onScrollElementChange={setFullscreenScrollEl}
            onSnapshotReadyChange={setFullscreenSnapshotReady}
            onFetchingChange={setFullscreenFetching}
            liveAnimationBus={liveAnimationBus}
          />
        </Suspense>
      ) : null}
    </>
  )

  if (isMobile) {
    return (
      <Suspense fallback={<TableSkeleton rows={8} columns={1} />}>
        <MobileLogs
          filters={filters}
          filterCount={filterCount}
          isAdmin={isAdmin}
          updating={isAutoRefresh}
          onUpdatingChange={setIsAutoRefresh}
          liveBadge={
            isAutoRefresh ? (
              <LiveStatusBadge
                status={live.status}
                bursting={live.bursting}
                pendingCount={live.pendingCount}
                pauseReason={live.pauseReason}
                onTogglePause={toggleLivePause}
              />
            ) : null
          }
          menuRef={fullscreenTriggerRef}
          appearance={appearance}
          sessions={sessions}
          errors={errors}
          stats={
            filterCount > 0 ? (
              <UsageLogsStatsPanel filters={apiFilters} />
            ) : null
          }
          appearanceControls={
            <LogsAppearanceControls
              appearance={appearance}
              onAppearanceChange={handleAppearanceChange}
              hasCustomWidths={hasCustomWidths}
            />
          }
          renderTable={renderTable}
          onApply={applyFilters}
          onReset={handleClearFilters}
          onOpenDetail={openDetail}
          onExport={canExport ? () => setExportOpen(true) : undefined}
          onFullscreen={() => void enterFullscreen()}
          onRefresh={() => void handleRefresh()}
        />
        {dialogs}
      </Suspense>
    )
  }

  return (
    <PageHeader
      title={VIEW_TITLES.logs}
      description={VIEW_DESCRIPTIONS.logs}
      fluid
    >
      <div className='space-y-2.5 sm:space-y-3'>
        {sessions}
        {errors}
        {filterCount > 0 ? <UsageLogsStatsPanel filters={apiFilters} /> : null}
        <Collapsible open={isFilterOpen} onOpenChange={handleFilterOpenChange}>
          <div className='flex flex-wrap items-center justify-between gap-2 sm:gap-3'>
            <div className='flex flex-wrap items-center gap-2'>
              <div
                role='group'
                aria-label='日志存储层级'
                className='inline-flex items-center rounded-lg border border-border/60 bg-muted/40 p-0.5 text-xs'
              >
                <button
                  type='button'
                  aria-pressed={!isArchiveTier}
                  onClick={() =>
                    applyFilters({ ...filtersRef.current, tier: undefined })
                  }
                  className={cn(
                    'rounded-md px-2.5 py-1 font-medium transition-colors',
                    !isArchiveTier
                      ? 'bg-background text-foreground shadow-xs'
                      : 'text-muted-foreground hover:text-foreground'
                  )}
                >
                  详细日志（热）
                </button>
                <button
                  type='button'
                  aria-pressed={isArchiveTier}
                  onClick={() =>
                    applyFilters({ ...filtersRef.current, tier: 'archive' })
                  }
                  className={cn(
                    'rounded-md px-2.5 py-1 font-medium transition-colors',
                    isArchiveTier
                      ? 'bg-background text-foreground shadow-xs'
                      : 'text-muted-foreground hover:text-foreground'
                  )}
                >
                  30 天清洗归档
                </button>
              </div>
              <CollapsibleTrigger asChild>
                <button
                  type='button'
                  className='inline-flex cursor-pointer items-center gap-1.5 rounded-lg border border-border/60 bg-card px-3 py-1.5 text-sm text-muted-foreground transition-colors select-none hover:border-border hover:text-foreground'
                >
                  <Filter className='h-3.5 w-3.5' />
                  <span>筛选条件</span>
                  {filterCount > 0 ? (
                    <Badge
                      variant='secondary'
                      className='h-4.5 min-w-[18px] rounded-full bg-primary/10 px-1 text-[10px] text-primary'
                    >
                      {filterCount}
                    </Badge>
                  ) : null}
                  <ChevronDown
                    className={cn(
                      'h-3.5 w-3.5 text-muted-foreground/50 transition-transform duration-200',
                      isFilterOpen && 'rotate-180'
                    )}
                  />
                </button>
              </CollapsibleTrigger>
            </div>
            <div className='flex flex-wrap items-center gap-1'>
              {canExport ? (
                <Button
                  variant='outline'
                  size='sm'
                  className='h-8 gap-1.5 text-xs'
                  onClick={() => setExportOpen(true)}
                >
                  <Download className='h-3.5 w-3.5' />
                  导出
                </Button>
              ) : null}
              <div className='hidden md:inline-flex'>
                <ColumnVisibilityDropdown
                  hidden={hiddenColumns}
                  onChange={handleHiddenColumnsChange}
                />
              </div>
              <LogsAppearancePopover
                appearance={appearance}
                onAppearanceChange={handleAppearanceChange}
                hasCustomWidths={hasCustomWidths}
                onResetWidths={handleResetAllColumnWidths}
              />
              <ToolbarIconButton
                ref={fullscreenTriggerRef}
                label='全屏显示'
                onClick={() => void enterFullscreen()}
              >
                <Expand className='h-3.5 w-3.5' aria-hidden='true' />
              </ToolbarIconButton>
              <ToolbarIconButton
                label='刷新日志'
                disabled={isFullscreen}
                onClick={() => void handleRefresh()}
              >
                <RefreshCw
                  aria-hidden='true'
                  className={cn(
                    'h-3.5 w-3.5',
                    isRefreshing && 'animate-spin motion-reduce:animate-none'
                  )}
                />
              </ToolbarIconButton>
              <div className='ml-1 flex items-center gap-1.5 border-l border-border/40 pl-2'>
                {isAutoRefresh ? (
                  <LiveStatusBadge
                    status={live.status}
                    bursting={live.bursting}
                    pendingCount={live.pendingCount}
                    pauseReason={live.pauseReason}
                    isMobile={isMobile}
                    onTogglePause={toggleLivePause}
                  />
                ) : null}
                <Switch
                  checked={isAutoRefresh}
                  onCheckedChange={setIsAutoRefresh}
                  disabled={isFullscreen}
                  aria-label={isAutoRefresh ? '暂停实时更新' : '开启实时更新'}
                />
              </div>
            </div>
          </div>
          <CollapsibleContent
            forceMount={filterOpened || undefined}
            className={cn(!isFilterOpen && 'hidden')}
          >
            {filterOpened ? (
              <div className='mt-3 rounded-lg border border-border/60 bg-card p-3 sm:p-4'>
                <UsageLogsFilters
                  isAdmin={isAdmin}
                  filters={filters}
                  onApply={applyFilters}
                  onReset={handleClearFilters}
                />
              </div>
            ) : null}
          </CollapsibleContent>
        </Collapsible>
        {isArchiveTier ? (
          <div className='flex flex-wrap items-center justify-between gap-2 rounded-lg border border-border/60 bg-muted/35 px-3 py-2 text-xs text-muted-foreground'>
            <span>
              当前为 30 天清洗归档冷表（默认每用户保留约 100
              条代表性请求，含免费请求，优先保留异常与慢请求，仅供历史排查）。
            </span>
            <button
              type='button'
              onClick={() =>
                applyFilters({ ...filtersRef.current, tier: undefined })
              }
              className='font-medium text-foreground underline-offset-4 hover:underline'
            >
              返回详细日志
            </button>
          </div>
        ) : null}
        <div className='overflow-hidden rounded-lg border border-border/60'>
          {renderTable()}
        </div>
      </div>
      {dialogs}
    </PageHeader>
  )
}
