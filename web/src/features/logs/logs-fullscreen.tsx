import { useEffect, useState } from 'react'
import { useQuery } from '@tanstack/react-query'
import type { UsageLogFilters } from '@/types/panel-usage-logs'
import { Eye, EyeOff, Minimize2 } from 'lucide-react'
import { formatCurrency } from '@/lib/usage-format'
import { Button } from '@/components/ui/button'
import { Separator } from '@/components/ui/separator'
import { Switch } from '@/components/ui/switch'
import type { LogsTableColumn } from './column-visibility'
import { LogsAppearanceControls } from './logs-appearance-popover'
import {
  DEFAULT_LOGS_APPEARANCE,
  type LogsAppearancePrefs,
  type LogsColumnId,
  type LogsColumnWidths,
} from './logs-display-prefs'
import { usageLogsOverviewQueryOptions } from './queries'
import { VirtualizedLogsTable, type OpenDetail } from './virtualized-logs-table'

const FULLSCREEN_HIDDEN_COLUMNS: readonly LogsTableColumn[] = ['provider']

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

export function LogsFullscreen({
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
}) {
  const [hideProvider, setHideProvider] = useState(false)
  const tz = Intl.DateTimeFormat().resolvedOptions().timeZone || 'UTC'
  const overview = useQuery(usageLogsOverviewQueryOptions(tz, 3000))
  const data = overview.data

  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      if (!event.defaultPrevented && event.key === 'Escape') onExit()
    }
    window.addEventListener('keydown', onKeyDown)
    return () => window.removeEventListener('keydown', onKeyDown)
  }, [onExit])

  return (
    <div
      className='fixed inset-0 z-[70] flex flex-col bg-background pt-safe pr-safe pb-safe pl-safe'
      role='dialog'
      aria-modal='true'
    >
      <div className='flex h-14 shrink-0 items-center justify-between gap-2 border-b bg-background/95 px-3 backdrop-blur supports-[backdrop-filter]:bg-background/70 sm:gap-4 sm:px-6'>
        <div className='min-w-0'>
          <div className='truncate text-base font-semibold tracking-tight'>
            {title}
          </div>
        </div>
        <div className='flex shrink-0 items-center gap-2 sm:gap-4'>
          <Button
            type='button'
            variant={hideProvider ? 'secondary' : 'outline'}
            size='sm'
            aria-pressed={hideProvider}
            aria-label={hideProvider ? '显示虚拟机列' : '隐藏虚拟机列'}
            onClick={() => setHideProvider((prev) => !prev)}
            className='gap-1.5 px-2.5 text-xs md:hidden pointer-coarse:inline-flex'
          >
            {hideProvider ? (
              <Eye className='h-3.5 w-3.5' />
            ) : (
              <EyeOff className='h-3.5 w-3.5' />
            )}
            <span>{hideProvider ? '显示虚拟机' : '隐藏虚拟机'}</span>
          </Button>
          <Button
            variant='outline'
            size='sm'
            onClick={onExit}
            className='gap-1.5 px-2.5 sm:gap-2 sm:px-3'
          >
            <Minimize2 className='h-4 w-4' />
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

      <div className='group fixed top-20 right-0 z-[80] hidden translate-x-[calc(100%-6px)] items-start transition-transform duration-300 focus-within:translate-x-0 hover:translate-x-0 md:flex pointer-coarse:hidden'>
        <div className='mt-4 h-16 w-1.5 rounded-l-sm bg-primary/20 group-hover:bg-primary/50' />
        <div className='flex w-72 flex-col gap-3 rounded-l-lg border border-r-0 bg-popover p-4 shadow-xl'>
          <div className='flex items-center justify-between gap-3'>
            <div className='text-sm font-medium'>隐藏虚拟机列</div>
            <Switch
              checked={hideProvider}
              onCheckedChange={setHideProvider}
              aria-label='隐藏虚拟机列'
            />
          </div>
          {onAppearanceChange ? (
            <>
              <Separator />
              <LogsAppearanceControls
                appearance={appearance}
                onAppearanceChange={onAppearanceChange}
                hasCustomWidths={hasCustomWidths}
                onResetWidths={() => onResetAllColumnWidths?.()}
              />
            </>
          ) : null}
        </div>
      </div>

      <div className='min-h-0 flex-1 p-2 sm:p-4'>
        <VirtualizedLogsTable
          filters={filters}
          autoRefreshEnabled
          autoRefreshIntervalMs={3000}
          hideStatusBar
          hideScrollToTop
          hiddenColumns={hideProvider ? FULLSCREEN_HIDDEN_COLUMNS : undefined}
          columnWidths={columnWidths}
          onColumnWidthChange={onColumnWidthChange}
          onResetColumnWidth={onResetColumnWidth}
          appearance={appearance}
          bodyClassName='h-[calc(100dvh_-_56px_-_16px_-_env(safe-area-inset-top)_-_env(safe-area-inset-bottom))] sm:h-[calc(100dvh_-_56px_-_32px_-_env(safe-area-inset-top)_-_env(safe-area-inset-bottom))] md:h-[calc(100dvh_-_56px_-_32px_-_40px_-_env(safe-area-inset-top)_-_env(safe-area-inset-bottom))]'
          onOpenDetail={onOpenDetail}
        />
      </div>
    </div>
  )
}
