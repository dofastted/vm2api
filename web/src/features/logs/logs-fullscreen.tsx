import { useId, useState, type RefObject } from 'react'
import { useQuery } from '@tanstack/react-query'
import type { UsageLogFilters } from '@/types/panel-usage-logs'
import { Minimize2, SlidersHorizontal } from 'lucide-react'
import { formatCurrency } from '@/lib/usage-format'
import { useIsMobile } from '@/hooks/use-mobile'
import { Button } from '@/components/ui/button'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogTitle,
} from '@/components/ui/dialog'
import { Label } from '@/components/ui/label'
import {
  Popover,
  PopoverContent,
  PopoverTrigger,
} from '@/components/ui/popover'
import { Separator } from '@/components/ui/separator'
import { Switch } from '@/components/ui/switch'
import type { LogsTableColumn } from './column-visibility'
import { LiveStatusBadge } from './live-status-badge'
import type { LiveLogsStatus, LivePauseReason } from './live-stream'
import { LogsAppearanceControls } from './logs-appearance-popover'
import {
  DEFAULT_LOGS_APPEARANCE,
  type LogsAppearancePrefs,
  type LogsColumnId,
  type LogsColumnWidths,
} from './logs-display-prefs'
import { usageLogsOverviewQueryOptions } from './queries'
import {
  VirtualizedLogsTable,
  type LiveAnimationBus,
  type OpenDetail,
} from './virtualized-logs-table'

const FULLSCREEN_HIDDEN_COLUMNS: readonly LogsTableColumn[] = ['provider']
const FULLSCREEN_POLL_INTERVAL_MS = 3000

const MS_FORMAT = new Intl.NumberFormat('zh-CN', {
  style: 'unit',
  unit: 'millisecond',
  unitDisplay: 'narrow',
  maximumFractionDigits: 0,
})

/** <1s 用毫秒，否则 1 位小数秒（hub `formatResponseTime`）。 */
function formatResponseTime(ms: number | null): string {
  if (ms == null || !Number.isFinite(ms)) return '-'
  if (ms < 1000) return MS_FORMAT.format(ms)
  return `${(ms / 1000).toFixed(1)}s`
}

function Metric({
  label,
  value,
  last,
}: {
  label: string
  value: string | number
  last?: boolean
}) {
  return (
    <div className={`flex flex-col justify-center ${last ? 'pl-5' : 'px-5'}`}>
      <div className='text-[10px] font-semibold tracking-wider text-muted-foreground uppercase'>
        {label}
      </div>
      <div className='font-mono text-xl leading-none font-bold tabular-nums'>
        {value}
      </div>
    </div>
  )
}

function LogsFullscreenBody({
  title,
  filters,
  columnWidths,
  onColumnWidthChange,
  onResetColumnWidth,
  hasCustomWidths = false,
  onResetAllColumnWidths,
  appearance = DEFAULT_LOGS_APPEARANCE,
  onAppearanceChange,
  onOpenDetail,
  onExit,
  liveStatus,
  liveBursting = false,
  livePauseReason = null,
  liveActive = false,
  livePollingFallback,
  livePendingCount = 0,
  liveScrolledPastHalfRow = false,
  livePaginationError = null,
  onLiveFlush,
  onRetryLogs,
  onToggleLivePause,
  onScrollElementChange,
  onSnapshotReadyChange,
  onFetchingChange,
  liveAnimationBus,
}: {
  title: string
  filters: UsageLogFilters
  columnWidths?: LogsColumnWidths
  onColumnWidthChange?: (col: LogsColumnId, width: number) => void
  onResetColumnWidth?: (col: LogsColumnId) => void
  hasCustomWidths?: boolean
  onResetAllColumnWidths?: () => void
  appearance?: LogsAppearancePrefs
  onAppearanceChange?: (next: LogsAppearancePrefs) => void
  onOpenDetail: OpenDetail
  onExit: () => void
  liveStatus?: LiveLogsStatus
  liveBursting?: boolean
  livePauseReason?: LivePauseReason | null
  liveActive?: boolean
  livePollingFallback?: boolean
  livePendingCount?: number
  liveScrolledPastHalfRow?: boolean
  livePaginationError?: Error | null
  onLiveFlush?: () => void
  onRetryLogs?: (actions: {
    refetch: () => void
    fetchNextPage: () => void
  }) => void
  onToggleLivePause?: () => void
  onScrollElementChange?: (el: HTMLDivElement | null) => void
  onSnapshotReadyChange?: (ready: boolean) => void
  onFetchingChange?: (fetching: boolean) => void
  liveAnimationBus?: LiveAnimationBus
}) {
  const isMobile = useIsMobile()
  const [hideProvider, setHideProvider] = useState(false)
  const hideProviderSwitchId = useId()
  const tz = Intl.DateTimeFormat().resolvedOptions().timeZone || 'UTC'
  const overview = useQuery(
    usageLogsOverviewQueryOptions(tz, FULLSCREEN_POLL_INTERVAL_MS)
  )
  const data = overview.data

  return (
    <>
      <div className='flex h-14 shrink-0 items-center justify-between gap-2 border-b bg-background/95 px-3 backdrop-blur supports-[backdrop-filter]:bg-background/70 sm:gap-4 sm:px-6'>
        <div className='min-w-0'>
          <DialogTitle className='truncate text-base font-semibold tracking-tight'>
            {title}
          </DialogTitle>
          <DialogDescription className='sr-only'>
            全屏实时请求日志与概览指标
          </DialogDescription>
        </div>
        <div className='flex shrink-0 items-center gap-2 sm:gap-3'>
          {liveStatus ? (
            <LiveStatusBadge
              status={liveStatus}
              bursting={liveBursting}
              pendingCount={livePendingCount}
              pauseReason={livePauseReason}
              pollIntervalMs={FULLSCREEN_POLL_INTERVAL_MS}
              isMobile={isMobile}
              onTogglePause={onToggleLivePause}
            />
          ) : null}
          <Popover>
            <PopoverTrigger asChild>
              <Button
                type='button'
                variant='outline'
                size='sm'
                aria-label='全屏显示设置'
                className='gap-1.5 px-2.5 text-xs'
              >
                <SlidersHorizontal className='h-3.5 w-3.5' aria-hidden='true' />
                <span>显示设置</span>
              </Button>
            </PopoverTrigger>
            <PopoverContent align='end' className='z-[80] w-72 p-3.5'>
              <div className='flex flex-col gap-3'>
                <div className='flex items-center justify-between gap-3'>
                  <Label
                    htmlFor={hideProviderSwitchId}
                    className='cursor-pointer text-sm font-medium'
                  >
                    隐藏虚拟机列
                  </Label>
                  <Switch
                    id={hideProviderSwitchId}
                    checked={hideProvider}
                    onCheckedChange={setHideProvider}
                  />
                </div>
                {onAppearanceChange ? (
                  <>
                    <Separator />
                    <LogsAppearanceControls
                      appearance={appearance}
                      onAppearanceChange={onAppearanceChange}
                      hasCustomWidths={hasCustomWidths}
                      onResetWidths={
                        isMobile ? undefined : () => onResetAllColumnWidths?.()
                      }
                    />
                  </>
                ) : null}
              </div>
            </PopoverContent>
          </Popover>
          <Button
            type='button'
            variant='outline'
            size='sm'
            onClick={onExit}
            className='gap-1.5 px-2.5 sm:gap-2 sm:px-3'
          >
            <Minimize2 className='h-4 w-4' aria-hidden='true' />
            退出全屏
          </Button>
          <div className='hidden h-full items-stretch divide-x divide-border/50 md:flex'>
            <Metric
              label='活跃 Session 数'
              value={
                overview.isError && !data
                  ? '概览加载失败'
                  : data
                    ? data.activeSessions
                    : '—'
              }
            />
            <Metric
              label='今日请求'
              value={
                overview.isError && !data
                  ? '概览加载失败'
                  : data
                    ? data.todayRequests
                    : '—'
              }
            />
            <Metric
              label='今日消费 · 实际计费'
              value={
                overview.isError && !data
                  ? '概览加载失败'
                  : data
                    ? formatCurrency(data.todayActualCost ?? 0, 2)
                    : '—'
              }
            />
            <Metric
              label='平均响应时间'
              value={
                overview.isError && !data
                  ? '概览加载失败'
                  : data
                    ? formatResponseTime(data.todayAvgDurationMs ?? null)
                    : '—'
              }
              last
            />
          </div>
        </div>
      </div>

      <div className='min-h-0 flex-1 p-2 sm:p-4'>
        <VirtualizedLogsTable
          filters={filters}
          autoRefreshEnabled
          autoRefreshIntervalMs={FULLSCREEN_POLL_INTERVAL_MS}
          hideStatusBar
          hideScrollToTop
          hiddenColumns={hideProvider ? FULLSCREEN_HIDDEN_COLUMNS : undefined}
          columnWidths={columnWidths}
          onColumnWidthChange={onColumnWidthChange}
          onResetColumnWidth={onResetColumnWidth}
          appearance={appearance}
          bodyClassName='h-[calc(100dvh_-_56px_-_16px_-_env(safe-area-inset-top)_-_env(safe-area-inset-bottom))] sm:h-[calc(100dvh_-_56px_-_32px_-_env(safe-area-inset-top)_-_env(safe-area-inset-bottom))]'
          onOpenDetail={onOpenDetail}
          liveStatus={liveStatus}
          liveActive={liveActive}
          livePollingFallback={livePollingFallback}
          livePendingCount={livePendingCount}
          liveScrolledPastHalfRow={liveScrolledPastHalfRow}
          livePaginationError={livePaginationError}
          onLiveFlush={onLiveFlush}
          onRetryLogs={onRetryLogs}
          onScrollElementChange={onScrollElementChange}
          onSnapshotReadyChange={onSnapshotReadyChange}
          onFetchingChange={onFetchingChange}
          liveAnimationBus={liveAnimationBus}
        />
      </div>
    </>
  )
}

export function LogsFullscreen({
  open = true,
  returnFocusRef,
  onExit,
  ...props
}: {
  open?: boolean
  returnFocusRef?: RefObject<HTMLElement | null>
  title: string
  filters: UsageLogFilters
  columnWidths?: LogsColumnWidths
  onColumnWidthChange?: (col: LogsColumnId, width: number) => void
  onResetColumnWidth?: (col: LogsColumnId) => void
  hasCustomWidths?: boolean
  onResetAllColumnWidths?: () => void
  appearance?: LogsAppearancePrefs
  onAppearanceChange?: (next: LogsAppearancePrefs) => void
  onOpenDetail: OpenDetail
  onExit: () => void
  liveStatus?: LiveLogsStatus
  liveBursting?: boolean
  livePauseReason?: LivePauseReason | null
  liveActive?: boolean
  livePollingFallback?: boolean
  livePendingCount?: number
  liveScrolledPastHalfRow?: boolean
  livePaginationError?: Error | null
  onLiveFlush?: () => void
  onRetryLogs?: (actions: {
    refetch: () => void
    fetchNextPage: () => void
  }) => void
  onToggleLivePause?: () => void
  onScrollElementChange?: (el: HTMLDivElement | null) => void
  onSnapshotReadyChange?: (ready: boolean) => void
  onFetchingChange?: (fetching: boolean) => void
  liveAnimationBus?: LiveAnimationBus
}) {
  return (
    <Dialog
      open={open}
      onOpenChange={(next) => {
        if (!next) onExit()
      }}
    >
      <DialogContent
        showCloseButton={false}
        onCloseAutoFocus={(event) => {
          const trigger = returnFocusRef?.current
          if (trigger?.isConnected) {
            event.preventDefault()
            trigger.focus({ preventScroll: true })
          }
        }}
        className='fixed inset-0 top-0 left-0 z-[70] flex h-dvh max-h-none w-screen max-w-none translate-x-0 translate-y-0 flex-col gap-0 overflow-hidden rounded-none border-0 bg-background p-0 pt-safe pr-safe pb-safe pl-safe shadow-none sm:max-w-none'
      >
        {open ? <LogsFullscreenBody onExit={onExit} {...props} /> : null}
      </DialogContent>
    </Dialog>
  )
}
