import {
  lazy,
  memo,
  Suspense,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useRef,
  useState,
  type CSSProperties,
  type KeyboardEvent as ReactKeyboardEvent,
  type MouseEvent as ReactMouseEvent,
  type PointerEvent as ReactPointerEvent,
  type ReactNode,
} from 'react'
import { QueryClientContext, useInfiniteQuery } from '@tanstack/react-query'
import type { UsageLogFilters, UsageLogRow } from '@/types/panel-usage-logs'
import { ArrowRight, ArrowUp, Loader2 } from 'lucide-react'
import {
  calculateOutputRate,
  formatCurrency,
  formatDuration,
  formatTokenAmount,
  isNonBillingEndpoint,
} from '@/lib/usage-format'
import { cn } from '@/lib/utils'
import { useIsMobile } from '@/hooks/use-mobile'
import { useVirtualizedInfiniteList } from '@/hooks/use-virtualized-infinite-list'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from '@/components/ui/tooltip'
import { ModelVendorIcon } from '@/components/model-vendor-icon'
import { TableSkeleton } from '@/components/page-skeletons'
import type { LogsTableColumn } from './column-visibility'
import type { LiveMergeMeta } from './live-merge'
import type { LiveLogsStatus } from './live-stream'
import {
  ENDPOINT_COLUMN_HINT,
  EndpointHeadLabel,
  LOG_FOCUS_RING as FOCUS_RING,
  HrEndpointCell,
  ModelDisplayWithRedirect,
  StatusBadge,
  ThinkingEffortBadge,
  ThinkingEffortDisplay,
  TooltipButton,
} from './log-cells'
import {
  cacheReadTokenStyle,
  cacheWriteSplit,
  clientSessionLabel,
  copyText,
  dedupeUsageLogs,
  displayInputTokens,
  hasFastMode,
  isCommittedFailure,
  isInFlightLog,
  logRowKey,
  resolveLiveMeta,
  resolveModelAuditDisplay,
  statusTooltip,
} from './log-display'
import {
  DEFAULT_LOGS_APPEARANCE,
  LOGS_COLUMN_ORDER,
  LOGS_COLUMN_SPECS,
  clampColumnWidth,
  computeTableMinWidth,
  getColumnLayoutStyle,
  getLogsRowHeights,
  getLogsThemeClass,
  type LogsAppearancePrefs,
  type LogsColumnId,
  type LogsColumnWidths,
} from './logs-display-prefs'
import { ProviderCell } from './provider-chain-popover'
import {
  fetchUsageLogsPage,
  mergeFirstUsageLogsPage,
  usageLogsBatchQueryOptions,
} from './queries'
import { RelativeTime } from './relative-time'

const CostTooltipContent = lazy(() =>
  import('./cost-tooltip').then((m) => ({ default: m.CostTooltipContent }))
)

export function imageAmount(row: UsageLogRow) {
  const amount = row.costBreakdown?.imageBilling?.actual_usd
  return amount == null ? '未扣费' : formatCurrency(amount, 8)
}

const SCROLL_TOP_THRESHOLD = 500
const TIME_MODE_STORAGE_KEY = 'kin.logs.time-mode'

function readTimeMode(): 'relative' | 'absolute' {
  try {
    return typeof localStorage !== 'undefined' &&
      localStorage.getItem(TIME_MODE_STORAGE_KEY) === 'absolute'
      ? 'absolute'
      : 'relative'
  } catch {
    return 'relative'
  }
}

type LiveTickListener = () => void
const liveTickListeners = new Set<LiveTickListener>()
let liveTickInterval: number | null = null

// 单一 1s 心跳仅在存在在飞请求行时启动；无在飞请求时零定时器开销。
function subscribeToLiveTick(listener: LiveTickListener): () => void {
  liveTickListeners.add(listener)
  if (liveTickInterval == null && typeof window !== 'undefined') {
    liveTickInterval = window.setInterval(() => {
      for (const fn of liveTickListeners) fn()
    }, 1000)
  }
  return () => {
    liveTickListeners.delete(listener)
    if (liveTickListeners.size === 0 && liveTickInterval != null) {
      window.clearInterval(liveTickInterval)
      liveTickInterval = null
    }
  }
}

export function LiveElapsedDuration({
  startedAtMs,
  fallbackDurationMs,
}: {
  startedAtMs: number | null
  fallbackDurationMs?: number | null
}) {
  const [now, setNow] = useState(() => Date.now())
  const isActive = startedAtMs != null
  useEffect(() => {
    if (!isActive) return
    return subscribeToLiveTick(() => setNow(Date.now()))
  }, [isActive])
  if (startedAtMs == null) {
    return <span>{formatDuration(fallbackDurationMs)}</span>
  }
  return (
    <span
      data-live-elapsed='true'
      className='text-sky-700 tabular-nums dark:text-sky-300'
    >
      {formatDuration(Math.max(0, now - startedAtMs))}
    </span>
  )
}

export type DetailTab = 'summary' | 'logic-trace' | 'performance' | 'raw'

export type OpenDetail = (
  row: UsageLogRow,
  opts?: {
    tab?: DetailTab
    chainIndex?: number
    scrollToRedirect?: boolean
    event?: ReactMouseEvent<HTMLElement>
    triggerEl?: HTMLElement | null
    secondaryReturnFocusEl?: HTMLElement | null
  }
) => void

const CELL_BTN = `relative z-10 min-h-6 cursor-pointer rounded-xs ${FOCUS_RING}`
const MONO_CELL_BTN = `logs-text-mono w-full truncate text-left font-mono hover:underline ${CELL_BTN}`
const CELL_BTN_COL = `${CELL_BTN} flex w-full flex-col items-end leading-tight tabular-nums`
const DETAIL_BTN_CLASS = `inline-flex min-h-6 max-w-full min-w-0 cursor-pointer items-center gap-1.5 rounded-xs text-left after:absolute after:inset-0 after:z-0 ${FOCUS_RING}`

const TOOL_CONTINUATIONS_BTN_CLASS = `${CELL_BTN} inline-flex shrink-0 items-center rounded-md border border-cyan-300 bg-cyan-50 px-1.5 py-0 text-[10px] leading-tight font-medium text-cyan-800 hover:bg-cyan-100 dark:border-cyan-800 dark:bg-cyan-950/30 dark:text-cyan-300 dark:hover:bg-cyan-950/50 pointer-coarse:after:absolute pointer-coarse:after:-inset-2`

function ToolContinuationsButton({
  count,
  onClick,
}: {
  count: number
  onClick: (event: ReactMouseEvent<HTMLButtonElement>) => void
}) {
  return (
    <button
      type='button'
      data-slot='tool-continuations-badge'
      onClick={onClick}
      className={TOOL_CONTINUATIONS_BTN_CLASS}
    >
      工具续接 ×{count}
    </button>
  )
}

const FAST_BADGE =
  'text-[10px] leading-tight px-1 bg-orange-50 text-orange-700 border-orange-200 dark:bg-orange-950/30 dark:text-orange-300 dark:border-orange-800'
const CONTEXT_1M_BADGE =
  'text-[10px] leading-tight px-1 bg-purple-50 text-purple-700 border-purple-200 dark:bg-purple-950/30 dark:text-purple-300 dark:border-purple-800'
const TTL_BADGE =
  'text-[10px] leading-tight px-1 bg-blue-50 text-blue-700 border-blue-200 dark:bg-blue-950/30 dark:text-blue-300 dark:border-blue-800'

function HeadCell({
  col,
  style,
  className,
  title,
  isResizing,
  onResizePointerDown,
  onResizeDoubleClick,
  onResizeKeyDown,
  children,
}: {
  col: LogsColumnId
  style: CSSProperties
  className?: string
  title?: string
  isResizing: boolean
  onResizePointerDown: (
    col: LogsColumnId,
    event: ReactPointerEvent<HTMLDivElement>
  ) => void
  onResizeDoubleClick: (col: LogsColumnId) => void
  onResizeKeyDown: (
    col: LogsColumnId,
    event: ReactKeyboardEvent<HTMLDivElement>
  ) => void
  children: ReactNode
}) {
  return (
    <div
      data-col={col}
      style={style}
      role='columnheader'
      className={cn('relative flex h-full items-center px-1.5', className)}
    >
      <span
        className='block min-w-0 flex-1 truncate'
        title={title ?? (typeof children === 'string' ? children : undefined)}
      >
        {children}
      </span>
      <div
        data-logs-resize-handle=''
        data-col={col}
        data-resizing={isResizing ? 'true' : undefined}
        role='separator'
        aria-orientation='vertical'
        aria-label={`调整${LOGS_COLUMN_SPECS[col].label}列宽`}
        title='拖动调整列宽，双击复原'
        tabIndex={0}
        onPointerDown={(event) => onResizePointerDown(col, event)}
        onDoubleClick={(event) => {
          event.stopPropagation()
          onResizeDoubleClick(col)
        }}
        onKeyDown={(event) => onResizeKeyDown(col, event)}
      />
    </div>
  )
}

function CostBadges({ row }: { row: UsageLogRow }) {
  const speed =
    row.serviceTier === 'ultrafast'
      ? 'Ultrafast'
      : hasFastMode(row)
        ? 'fast'
        : null
  const context1m = Boolean(row.context1mApplied)
  if (speed && context1m) {
    return (
      <Badge
        variant='outline'
        className='gap-0 px-0.5 text-[9px] leading-3'
        title={`${speed} + 1M 上下文`}
      >
        <span className='text-orange-700 dark:text-orange-300'>{speed}</span>
        <span className='text-muted-foreground'>·</span>
        <span className='text-purple-700 dark:text-purple-300'>1M</span>
      </Badge>
    )
  }
  if (speed) {
    return (
      <Badge
        variant='outline'
        className={FAST_BADGE}
        title={`发送档位 ${speed}`}
      >
        {speed}
      </Badge>
    )
  }
  if (context1m) {
    return (
      <Badge variant='outline' className={CONTEXT_1M_BADGE}>
        1M
      </Badge>
    )
  }
  return null
}

export function rowInlineError(
  row: UsageLogRow,
  inFlight: boolean
): string | null {
  if (inFlight) return null
  const isErr =
    (row.statusCode != null && row.statusCode >= 400) ||
    isCommittedFailure(row.statusCode, row.finalState)
  return isErr ? row.errorLabel || row.errorCode || null : null
}

function RowDetailButton({
  row,
  inFlight,
  live,
  inlineError,
  onClick,
}: {
  row: UsageLogRow
  inFlight: boolean
  live: ReturnType<typeof resolveLiveMeta> | null
  inlineError: string | null | undefined
  onClick: (event: ReactMouseEvent<HTMLButtonElement>) => void
}) {
  return (
    <TooltipButton
      content={statusTooltip(row, inFlight, live)}
      onClick={onClick}
      buttonClassName={DETAIL_BTN_CLASS}
    >
      <span className='sr-only'>详情：</span>
      <StatusBadge
        statusCode={row.statusCode}
        finalState={row.finalState}
        inFlight={inFlight}
        livePhase={live?.phase}
      />
      {inlineError ? (
        <span
          className='logs-text-meta min-w-0 truncate font-medium text-muted-foreground'
          title={inlineError}
        >
          {inlineError}
        </span>
      ) : null}
    </TooltipButton>
  )
}

const LogRow = memo(function LogRow({
  row,
  hidden,
  timeMode,
  columnStyles,
  onOpenDetail,
}: {
  row: UsageLogRow
  hidden: (column: LogsTableColumn) => boolean
  timeMode: 'relative' | 'absolute'
  columnStyles: Record<LogsColumnId, CSSProperties>
  onOpenDetail: OpenDetail
}) {
  const inFlight = isInFlightLog(row)
  const live = inFlight ? resolveLiveMeta(row) : null
  const nonBilling = isNonBillingEndpoint(row.endpoint)
  const clientSession = clientSessionLabel(row)
  const cache = cacheWriteSplit({
    total: row.cacheCreationInputTokens,
    fiveM: row.cacheCreation5mInputTokens,
    oneH: row.cacheCreation1hInputTokens,
    ttl: row.cacheTtlApplied,
  })
  const cacheReadStyle = cacheReadTokenStyle(row.cacheReadInputTokens)
  const rate = calculateOutputRate(row.outputTokens, row.generationMs)
  const showRate = rate != null
  const effectiveTtftMs = live?.ttftMs ?? row.ttftMs
  const effectiveInputTokens = displayInputTokens(row)
  const billedInputTotal =
    row.inputTokens +
    (row.cacheCreationInputTokens ?? 0) +
    row.cacheReadInputTokens
  const hiddenPromptTokens = Math.max(
    0,
    effectiveInputTokens - billedInputTotal
  )
  const hidePendingTokens =
    inFlight && !effectiveInputTokens && !row.outputTokens
  const hidePendingCache =
    inFlight && !row.cacheCreationInputTokens && !row.cacheReadInputTokens
  const inlineError = rowInlineError(row, inFlight)
  const toolContinuations = row.toolContinuations ?? []
  const mergedToolNames = Array.from(
    new Set(toolContinuations.flatMap((c) => c.tools).filter(Boolean))
  )
  const mergedToolDurationMs = toolContinuations.reduce(
    (sum, c) =>
      sum + (c.durationMs != null && c.durationMs > 0 ? c.durationMs : 0),
    0
  )
  const openRow = (event: ReactMouseEvent<HTMLButtonElement>) =>
    onOpenDetail(row, { event, triggerEl: event.currentTarget })

  return (
    <>
      <div
        data-col='time'
        style={columnStyles.time}
        role='cell'
        className='logs-text-mono truncate pr-1.5 pl-3 font-mono'
      >
        <RelativeTime date={row.createdAt} mode={timeMode} fallback='-' />
      </div>
      {hidden('user') ? null : (
        <div
          data-col='user'
          style={columnStyles.user}
          role='cell'
          className='logs-text-body truncate px-1.5'
          title={row.userName ?? undefined}
        >
          {row.userName || '-'}
        </div>
      )}
      {hidden('key') ? null : (
        <div
          data-col='key'
          style={columnStyles.key}
          role='cell'
          className='logs-text-mono truncate px-1.5 font-mono'
          title={row.keyName ?? undefined}
        >
          {row.keyName || '-'}
        </div>
      )}
      {hidden('sessionId') ? null : (
        <div
          data-col='sessionId'
          style={columnStyles.sessionId}
          role='cell'
          className='px-1.5'
        >
          {row.sessionId ? (
            <TooltipButton
              delayDuration={300}
              side='bottom'
              buttonClassName={MONO_CELL_BTN}
              contentClassName='max-w-[500px] space-y-1'
              onClick={() => void copyText(row.sessionId!)}
              content={
                <>
                  <span className='block font-mono text-xs break-all'>
                    出站 {row.sessionId}
                  </span>
                  {clientSession && clientSession !== row.sessionId ? (
                    <span className='block font-mono text-xs break-all opacity-70'>
                      客户端 {clientSession}
                    </span>
                  ) : null}
                </>
              }
            >
              {row.sessionId}
            </TooltipButton>
          ) : (
            <span className='logs-text-mono font-mono text-muted-foreground'>
              -
            </span>
          )}
        </div>
      )}
      {hidden('ip') ? null : (
        <div
          data-col='ip'
          style={columnStyles.ip}
          role='cell'
          className='overflow-hidden px-1.5'
        >
          {row.clientIp ? (
            <button
              type='button'
              title='点击复制'
              className={MONO_CELL_BTN}
              onClick={() => void copyText(row.clientIp!)}
            >
              {row.clientIp}
            </button>
          ) : (
            <span className='logs-text-mono block font-mono text-muted-foreground'>
              —
            </span>
          )}
        </div>
      )}
      {hidden('provider') ? null : (
        <div
          data-col='provider'
          style={columnStyles.provider}
          role='cell'
          className='logs-text-body px-1.5'
        >
          <ProviderCell
            row={row}
            onChainItemClick={(chainIndex, event, popoverTriggerEl) =>
              onOpenDetail(row, {
                tab: 'logic-trace',
                chainIndex,
                event,
                triggerEl: event?.currentTarget ?? null,
                secondaryReturnFocusEl: popoverTriggerEl ?? null,
              })
            }
          />
        </div>
      )}
      <div
        data-col='model'
        style={columnStyles.model}
        role='cell'
        className='logs-text-mono px-1.5 font-mono'
      >
        <ModelDisplayWithRedirect
          row={row}
          onRedirectClick={(event) =>
            onOpenDetail(row, {
              scrollToRedirect: true,
              event,
              triggerEl: event.currentTarget,
            })
          }
        />
      </div>
      <HrEndpointCell row={row} style={columnStyles.endpoint} />
      {hidden('reasoningEffort') ? null : (
        <div
          data-col='reasoningEffort'
          style={columnStyles.reasoningEffort}
          role='cell'
          className='logs-text-mono relative z-20 overflow-visible px-1.5 font-mono'
        >
          <ThinkingEffortDisplay
            effort={row.reasoningEffort}
            actualEffort={row.actualReasoningEffort}
            actualResponseModel={row.actualResponseModel}
          />
        </div>
      )}
      {hidden('tokens') ? null : (
        <div
          data-col='tokens'
          style={columnStyles.tokens}
          role='cell'
          className='logs-text-mono px-1.5 text-right font-mono'
        >
          {hidePendingTokens ? (
            <span className='text-muted-foreground'>-</span>
          ) : (
            <TooltipButton
              align='end'
              onClick={openRow}
              buttonClassName={CELL_BTN_COL}
              contentClassName='space-y-1 text-xs'
              content={
                <>
                  <div>实际输入: {formatTokenAmount(effectiveInputTokens)}</div>
                  {effectiveInputTokens !== row.inputTokens ? (
                    <>
                      <div className='pl-2 text-muted-foreground'>
                        未缓存输入: {formatTokenAmount(row.inputTokens)}
                      </div>
                      {(row.cacheCreationInputTokens ?? 0) > 0 ? (
                        <div className='pl-2 text-muted-foreground'>
                          缓存写入:{' '}
                          {formatTokenAmount(row.cacheCreationInputTokens ?? 0)}
                        </div>
                      ) : null}
                      {row.cacheReadInputTokens > 0 ? (
                        <div className='pl-2 text-muted-foreground'>
                          缓存读取:{' '}
                          {formatTokenAmount(row.cacheReadInputTokens)}
                        </div>
                      ) : null}
                      {hiddenPromptTokens > 0 ? (
                        <div className='pl-2 text-muted-foreground'>
                          注入提示词(不计费):{' '}
                          {formatTokenAmount(hiddenPromptTokens)}
                        </div>
                      ) : null}
                    </>
                  ) : null}
                  <div>输出: {formatTokenAmount(row.outputTokens)}</div>
                </>
              }
            >
              <span>
                <span className='logs-text-meta mr-0.5 text-muted-foreground/75'>
                  ↑
                </span>
                {formatTokenAmount(effectiveInputTokens)}
              </span>
              <span className='text-muted-foreground'>
                <span className='logs-text-meta mr-0.5 opacity-75'>↓</span>
                {formatTokenAmount(row.outputTokens)}
              </span>
            </TooltipButton>
          )}
        </div>
      )}
      {hidden('cache') ? null : (
        <div
          data-col='cache'
          style={columnStyles.cache}
          role='cell'
          className='logs-text-mono px-1.5 text-right font-mono'
        >
          {hidePendingCache ? (
            <span className='text-muted-foreground'>-</span>
          ) : (
            <TooltipButton
              align='end'
              onClick={openRow}
              buttonClassName={CELL_BTN_COL}
              contentClassName='space-y-1 text-xs'
              content={
                <>
                  <div className='font-medium'>缓存写入</div>
                  <div className='pl-2'>
                    5m: {formatTokenAmount(cache.fiveM)}
                  </div>
                  <div className='pl-2'>
                    1h: {formatTokenAmount(cache.oneH)}
                  </div>
                  <div className='mt-1 font-medium'>缓存读取</div>
                  <div className='pl-2'>
                    {formatTokenAmount(row.cacheReadInputTokens)}
                    {cacheReadStyle.tier !== 'none' ? (
                      <span className='ml-1 text-muted-foreground'>
                        ({cacheReadStyle.label})
                      </span>
                    ) : null}
                  </div>
                </>
              }
            >
              <div className='flex w-full items-center gap-1'>
                {row.cacheTtlApplied ? (
                  <Badge variant='outline' className={TTL_BADGE}>
                    {row.cacheTtlApplied}
                  </Badge>
                ) : null}
                <span className='ml-auto'>
                  <span className='logs-text-meta mr-0.5 font-sans text-muted-foreground/75'>
                    写
                  </span>
                  {formatTokenAmount(row.cacheCreationInputTokens ?? 0)}
                </span>
              </div>
              <span
                data-cache-read-tier={cacheReadStyle.tier}
                className={cacheReadStyle.className}
              >
                <span className='logs-text-meta mr-0.5 font-sans opacity-75'>
                  读
                </span>
                {formatTokenAmount(row.cacheReadInputTokens)}
              </span>
            </TooltipButton>
          )}
        </div>
      )}
      {hidden('cost') ? null : (
        <div
          data-col='cost'
          style={columnStyles.cost}
          role='cell'
          className='logs-text-mono px-1.5 text-right font-mono'
        >
          {!row.costBreakdown?.imageBilling &&
          (nonBilling || row.costUsd == null) ? (
            '-'
          ) : (
            <TooltipButton
              align='end'
              onClick={openRow}
              buttonClassName={`inline-flex items-center gap-1 ${CELL_BTN}`}
              contentClassName='max-w-[320px] p-3'
              content={
                <Suspense fallback='计费详情加载中…'>
                  <CostTooltipContent row={row} />
                </Suspense>
              }
            >
              {row.costBreakdown?.imageBilling
                ? imageAmount(row)
                : formatCurrency(row.actualCostUsd ?? row.costUsd, 6)}
              <CostBadges row={row} />
            </TooltipButton>
          )}
        </div>
      )}
      {hidden('performance') ? null : (
        <div
          data-col='performance'
          style={columnStyles.performance}
          role='cell'
          className='logs-text-mono min-w-0 overflow-hidden px-1.5 text-right font-mono'
        >
          <TooltipButton
            align='end'
            onClick={openRow}
            buttonClassName={CELL_BTN_COL}
            contentClassName='space-y-1 text-xs'
            content={
              <>
                <div>
                  {inFlight ? '已耗时' : '总耗时'}:{' '}
                  {inFlight && live?.startedAtMs != null ? (
                    <LiveElapsedDuration
                      startedAtMs={live.startedAtMs}
                      fallbackDurationMs={row.durationMs}
                    />
                  ) : (
                    formatDuration(row.durationMs)
                  )}
                </div>
                {row.firstByteMs != null ? (
                  <div>
                    首字节时间（TTFB）: {formatDuration(row.firstByteMs)}
                  </div>
                ) : null}
                {effectiveTtftMs != null ? (
                  <div>
                    首 Token 时间（TTFT）: {formatDuration(effectiveTtftMs)}
                  </div>
                ) : null}
                {row.generationMs != null && row.generationMs > 0 ? (
                  <div>
                    上游输出时间（含推理）: {formatDuration(row.generationMs)}
                  </div>
                ) : null}
                {showRate ? <div>输出速率: {rate.toFixed(1)} tok/s</div> : null}
              </>
            }
          >
            {inFlight && live?.startedAtMs != null ? (
              <LiveElapsedDuration
                startedAtMs={live.startedAtMs}
                fallbackDurationMs={row.durationMs}
              />
            ) : (
              <span>{formatDuration(row.durationMs)}</span>
            )}
            {(effectiveTtftMs != null && effectiveTtftMs > 0) || showRate ? (
              <span
                className='logs-text-meta truncate text-muted-foreground'
                style={{ maxWidth: '100%' }}
              >
                {[
                  effectiveTtftMs != null && effectiveTtftMs > 0
                    ? `TTFT ${formatDuration(effectiveTtftMs)}`
                    : null,
                  showRate ? `${rate.toFixed(0)} t/s` : null,
                ]
                  .filter(Boolean)
                  .join(' · ')}
              </span>
            ) : null}
          </TooltipButton>
        </div>
      )}
      <div
        data-col='status'
        style={columnStyles.status}
        role='cell'
        className='logs-text-body truncate pr-3 pl-1.5'
      >
        <div className='flex max-w-full items-center gap-1.5'>
          <RowDetailButton
            row={row}
            inFlight={inFlight}
            live={live}
            inlineError={inlineError}
            onClick={openRow}
          />
          {!inlineError && toolContinuations.length > 0 ? (
            <Tooltip delayDuration={250}>
              <TooltipTrigger asChild>
                <ToolContinuationsButton
                  count={toolContinuations.length}
                  onClick={(event) =>
                    onOpenDetail(row, {
                      tab: 'logic-trace',
                      event,
                      triggerEl: event.currentTarget,
                    })
                  }
                />
              </TooltipTrigger>
              <TooltipContent
                side='bottom'
                className='max-w-xs space-y-1 text-xs'
              >
                <div className='font-medium'>
                  已合并 {toolContinuations.length} 次零 Token 工具调用
                </div>
                {mergedToolNames.length > 0 ? (
                  <div className='font-mono text-[11px] text-muted-foreground'>
                    工具: {mergedToolNames.join(', ')}
                  </div>
                ) : null}
                {mergedToolDurationMs > 0 ? (
                  <div className='text-muted-foreground'>
                    续接耗时: {formatDuration(mergedToolDurationMs)}
                  </div>
                ) : null}
              </TooltipContent>
            </Tooltip>
          ) : null}
        </div>
      </div>
    </>
  )
})

/** 手机端（<md）紧凑 3 行日志卡片行，复用同一虚拟列表数据源与点击详情回调。 */
const MobileLogRow = memo(function MobileLogRow({
  row,
  hidden,
  timeMode,
  onOpenDetail,
}: {
  row: UsageLogRow
  hidden: (column: LogsTableColumn) => boolean
  timeMode: 'relative' | 'absolute'
  onOpenDetail: OpenDetail
}) {
  const inFlight = isInFlightLog(row)
  const live = inFlight ? resolveLiveMeta(row) : null
  const nonBilling = isNonBillingEndpoint(row.endpoint)
  const audit = resolveModelAuditDisplay(row)
  const model = audit.primaryBillingModel
  const endpointLabel =
    row.method && row.endpoint ? `${row.method} ${row.endpoint}` : row.endpoint
  const effectiveTtftMs = live?.ttftMs ?? row.ttftMs
  const effectiveInputTokens = displayInputTokens(row)
  const hidePendingTokens =
    inFlight && !effectiveInputTokens && !row.outputTokens
  const hidePendingCache =
    inFlight && !row.cacheCreationInputTokens && !row.cacheReadInputTokens
  const cacheReadStyle = cacheReadTokenStyle(row.cacheReadInputTokens)
  const inlineError = rowInlineError(row, inFlight)
  const toolContinuations = row.toolContinuations ?? []

  return (
    <div
      data-slot='mobile-log-row'
      className='flex w-full min-w-0 flex-col justify-center gap-1 px-3 py-2'
    >
      <div className='flex min-w-0 items-center justify-between gap-2'>
        <div className='flex min-w-0 flex-1 items-center gap-1.5'>
          <RowDetailButton
            row={row}
            inFlight={inFlight}
            live={live}
            inlineError={inlineError}
            onClick={(event) =>
              onOpenDetail(row, { event, triggerEl: event.currentTarget })
            }
          />
          {!inlineError && toolContinuations.length > 0 ? (
            <ToolContinuationsButton
              count={toolContinuations.length}
              onClick={(event) =>
                onOpenDetail(row, {
                  tab: 'logic-trace',
                  event,
                  triggerEl: event.currentTarget,
                })
              }
            />
          ) : !inlineError && row.userName ? (
            <span className='logs-text-body min-w-0 truncate text-muted-foreground'>
              {row.userName}
            </span>
          ) : null}
        </div>
        <span className='logs-text-meta shrink-0 font-mono text-muted-foreground tabular-nums'>
          <RelativeTime date={row.createdAt} mode={timeMode} fallback='-' />
        </span>
      </div>
      <div className='flex min-w-0 items-center justify-between gap-2'>
        <div className='logs-text-mono flex min-w-0 flex-1 items-center gap-1.5 font-mono'>
          {model ? <ModelVendorIcon modelId={model} /> : null}
          <span className='min-w-0 truncate font-medium text-foreground'>
            {model || endpointLabel || '-'}
          </span>
          {audit.hasRedirect ? (
            <Badge
              variant='outline'
              className='shrink-0 border-blue-300 px-1 py-0 text-[10px] text-blue-700 dark:border-blue-700 dark:text-blue-300'
            >
              <ArrowRight className='h-2.5 w-2.5' />
            </Badge>
          ) : null}
          {row.reasoningEffort || row.actualReasoningEffort ? (
            <ThinkingEffortBadge
              effort={row.reasoningEffort}
              actualEffort={row.actualReasoningEffort}
              actualResponseModel={row.actualResponseModel}
            />
          ) : null}
        </div>
        {hidden('provider') ? null : (
          // 单个编号只有悬停说明，点它要落到整行上；重试多次的按钮照常能点。
          <div className='pointer-events-none relative z-10 max-w-[42%] shrink-0 overflow-hidden **:data-[slot=popover-trigger]:pointer-events-auto'>
            <ProviderCell
              row={row}
              onChainItemClick={(chainIndex, event, popoverTriggerEl) =>
                onOpenDetail(row, {
                  tab: 'logic-trace',
                  chainIndex,
                  event,
                  triggerEl: event?.currentTarget ?? null,
                  secondaryReturnFocusEl: popoverTriggerEl ?? null,
                })
              }
            />
          </div>
        )}
      </div>
      <div className='logs-text-meta flex min-w-0 items-center gap-2 font-mono text-muted-foreground tabular-nums'>
        <span className='shrink-0'>
          {inFlight && live?.startedAtMs != null ? (
            <LiveElapsedDuration
              startedAtMs={live.startedAtMs}
              fallbackDurationMs={row.durationMs}
            />
          ) : (
            formatDuration(row.durationMs)
          )}
        </span>
        {effectiveTtftMs != null && effectiveTtftMs > 0 ? (
          <span className='shrink-0'>
            TTFT {formatDuration(effectiveTtftMs)}
          </span>
        ) : null}
        {hidePendingTokens ? null : (
          <span className='min-w-0 truncate'>
            ↑{formatTokenAmount(effectiveInputTokens)} ↓
            {formatTokenAmount(row.outputTokens)}
          </span>
        )}
        {!hidden('cache') &&
        !hidePendingCache &&
        row.cacheReadInputTokens > 0 ? (
          <span
            data-cache-read-tier={cacheReadStyle.tier}
            className={cn('shrink-0', cacheReadStyle.className)}
            title={
              cacheReadStyle.tier !== 'none'
                ? `缓存读取: ${formatTokenAmount(row.cacheReadInputTokens)} (${cacheReadStyle.label})`
                : `缓存读取: ${formatTokenAmount(row.cacheReadInputTokens)}`
            }
          >
            <span className='mr-0.5 font-sans opacity-75'>读</span>
            {formatTokenAmount(row.cacheReadInputTokens)}
          </span>
        ) : null}
        {!row.costBreakdown?.imageBilling &&
        (nonBilling || row.costUsd == null) ? null : (
          <span className='ml-auto inline-flex shrink-0 items-center gap-1 text-foreground/90'>
            {row.costBreakdown?.imageBilling
              ? imageAmount(row)
              : formatCurrency(row.actualCostUsd ?? row.costUsd, 4)}
            <CostBadges row={row} />
          </span>
        )}
      </div>
    </div>
  )
})

export type LiveAnimationBus = {
  subscribe: (listener: (meta: LiveMergeMeta) => void) => () => void
}

const LIVE_ANNOUNCEMENT_THROTTLE_MS = 5000

/** 换掉手机上的默认卡片行；高度按行给，展开的那行可以更高。 */
export type LogCard = {
  height: (row: UsageLogRow) => number
  render: (row: UsageLogRow, timeMode: 'relative' | 'absolute') => ReactNode
}

/**
 * 键集游标的无限虚拟列表（hub `VirtualizedLogsTable`）。
 * 轮询只在列表停在顶部附近时进行：往下翻时重拉所有已加载页既慢又会打乱阅读。
 */
export function VirtualizedLogsTable({
  filters,
  autoRefreshEnabled,
  autoRefreshIntervalMs = 5000,
  hiddenColumns,
  columnWidths,
  onColumnWidthChange,
  onResetColumnWidth,
  appearance = DEFAULT_LOGS_APPEARANCE,
  hideStatusBar = false,
  hideScrollToTop = false,
  bodyClassName,
  onOpenDetail,
  liveStatus,
  liveActive = false,
  livePollingFallback,
  livePendingCount = 0,
  liveScrolledPastHalfRow = false,
  livePaginationError = null,
  onLiveFlush,
  onRetryLogs,
  onScrollElementChange,
  onSnapshotReadyChange,
  onFetchingChange,
  liveAnimationBus,
  onClearFilters,
  card,
  inFlightOnly = false,
}: {
  filters: UsageLogFilters
  autoRefreshEnabled: boolean
  autoRefreshIntervalMs?: number
  hiddenColumns?: readonly LogsTableColumn[]
  columnWidths?: LogsColumnWidths
  onColumnWidthChange?: (col: LogsColumnId, width: number) => void
  onResetColumnWidth?: (col: LogsColumnId) => void
  appearance?: LogsAppearancePrefs
  hideStatusBar?: boolean
  hideScrollToTop?: boolean
  bodyClassName?: string
  onOpenDetail: OpenDetail
  liveStatus?: LiveLogsStatus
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
  onScrollElementChange?: (el: HTMLDivElement | null) => void
  onSnapshotReadyChange?: (ready: boolean) => void
  onFetchingChange?: (fetching: boolean) => void
  liveAnimationBus?: LiveAnimationBus
  onClearFilters?: () => void
  card?: LogCard
  /** 只看进行中。后端没有这个条件；进行中的请求都并在第一页，不用往后翻。 */
  inFlightOnly?: boolean
}) {
  const isMobile = useIsMobile()
  const rowHeights = getLogsRowHeights(appearance.fontSize)
  const rowHeight = isMobile ? rowHeights.mobile : rowHeights.desktop
  const tableRootRef = useRef<HTMLDivElement>(null)
  const scrolledDownRef = useRef(false)
  // 周期 GET 仅在明确处于轮询降级（liveStatus === 'polling'）或未启用 SSE（liveStatus === undefined）时开启；
  // SSE 建连/重连/握手重试期间（reconnecting/live/paused）一律隔离轮询。
  const pollingFallback =
    livePollingFallback ??
    (!liveActive && (liveStatus === undefined || liveStatus === 'polling'))
  const pollingFallbackRef = useRef(pollingFallback)
  pollingFallbackRef.current = pollingFallback
  const [resizingCol, setResizingCol] = useState<LogsColumnId | null>(null)
  const [draftColumnWidths, setDraftColumnWidths] =
    useState<LogsColumnWidths | null>(null)
  const resizeCleanupRef = useRef<(() => void) | null>(null)
  const liveShiftTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null)
  const clearLiveShifting = useCallback(() => {
    if (liveShiftTimerRef.current !== null) {
      clearTimeout(liveShiftTimerRef.current)
      liveShiftTimerRef.current = null
    }
    if (tableRootRef.current) {
      delete tableRootRef.current.dataset.liveShifting
    }
  }, [])
  useEffect(() => {
    return () => {
      resizeCleanupRef.current?.()
      clearLiveShifting()
    }
  }, [clearLiveShifting])
  const [timeMode, setTimeMode] = useState<'relative' | 'absolute'>(
    readTimeMode
  )
  const toggleTimeMode = () => {
    setTimeMode((prev) => {
      const next = prev === 'relative' ? 'absolute' : 'relative'
      try {
        localStorage.setItem(TIME_MODE_STORAGE_KEY, next)
      } catch {
        // noop
      }
      return next
    })
  }
  const queryClient = useContext(QueryClientContext)
  const batchQueryOptions = usageLogsBatchQueryOptions({
    filters,
    pollMs: autoRefreshIntervalMs,
    shouldPoll: () =>
      autoRefreshEnabled &&
      !scrolledDownRef.current &&
      pollingFallbackRef.current,
    liveActive,
    pollingFallback,
  })
  const query = useInfiniteQuery(batchQueryOptions)
  const {
    data,
    fetchNextPage,
    hasNextPage: morePages,
    isFetching,
    isFetchNextPageError,
    isFetchingNextPage,
    isPlaceholderData,
    refetch,
  } = query
  const hasNextPage = morePages && !inFlightOnly
  const snapshotReady = Boolean(data && !isPlaceholderData)
  const fetchingAny = Boolean(
    isFetching ||
    isFetchingNextPage ||
    query.isPaused ||
    (query.fetchStatus && query.fetchStatus !== 'idle')
  )
  useEffect(() => {
    onSnapshotReadyChange?.(snapshotReady)
  }, [snapshotReady, onSnapshotReadyChange])
  useEffect(() => {
    onFetchingChange?.(fetchingAny)
  }, [fetchingAny, onFetchingChange])
  const allLogs = useMemo(() => {
    const rows = dedupeUsageLogs(data?.pages.flatMap((page) => page.logs) ?? [])
    return inFlightOnly ? rows.filter(isInFlightLog) : rows
  }, [data, inFlightOnly])
  const isForwardPaginationError = useMemo(() => {
    if (livePaginationError) return true
    if (!query.error) return false
    const state = queryClient?.getQueryState(batchQueryOptions.queryKey)
    const fetchMeta = (
      state as
        | { fetchMeta?: { fetchMore?: { direction?: string } } | null }
        | undefined
    )?.fetchMeta
    return fetchMeta?.fetchMore?.direction === 'forward'
  }, [
    livePaginationError,
    query.error,
    queryClient,
    batchQueryOptions.queryKey,
  ])

  const handleRetryLogs = useCallback(() => {
    const actions = {
      refetch: () => {
        void refetch?.()
      },
      fetchNextPage: () => {
        void fetchNextPage?.()
      },
    }
    if (onRetryLogs) {
      onRetryLogs(actions)
      return
    }
    if (isForwardPaginationError && typeof fetchNextPage === 'function') {
      actions.fetchNextPage()
    } else if (typeof refetch === 'function') {
      actions.refetch()
    } else if (hasNextPage && typeof fetchNextPage === 'function') {
      actions.fetchNextPage()
    }
  }, [
    onRetryLogs,
    isForwardPaginationError,
    fetchNextPage,
    hasNextPage,
    refetch,
  ])

  const paginationError = useMemo(
    () =>
      livePaginationError ??
      (allLogs.length > 0 && query.error
        ? query.error instanceof Error
          ? query.error
          : new Error(String(query.error))
        : null),
    [livePaginationError, allLogs.length, query.error]
  )
  const pages = data?.pages
  const pageCount = pages?.length ?? 0
  const lastPageEmpty =
    !!pages?.length && pages[pages.length - 1].logs.length === 0
  // 翻页失败时 TanStack 保留上一页的游标，须等用户刷新或切换筛选后再翻页。
  const canAutoFetch = Boolean(
    hasNextPage &&
    !isFetchNextPageError &&
    !paginationError &&
    !isPlaceholderData
  )

  const {
    parentRef,
    rowVirtualizer,
    virtualItems,
    showScrollToTop,
    handleScroll,
    scrollToTop,
    resetScrollPosition,
  } = useVirtualizedInfiniteList({
    itemCount: allLogs.length,
    hasNextPage: canAutoFetch && !lastPageEmpty,
    isFetchingNextPage,
    fetchNextPage,
    estimateSize: (index) => {
      const row = card && allLogs[index]
      return row ? card.height(row) : rowHeight
    },
    overscan: 10,
    loadMoreThreshold: 5,
    scrollTopThreshold: SCROLL_TOP_THRESHOLD,
    getItemKey: (index) => {
      const row = allLogs[index]
      return (row && logRowKey(row)) || `loader-${index}`
    },
  })
  scrolledDownRef.current = showScrollToTop
  const scrollContainerCallbackRef = useCallback(
    (node: HTMLDivElement | null) => {
      ;(parentRef as { current: HTMLDivElement | null }).current = node
      onScrollElementChange?.(node)
    },
    [parentRef, onScrollElementChange]
  )
  const handleTableScroll = useCallback(() => {
    clearLiveShifting()
    handleScroll()
  }, [clearLiveShifting, handleScroll])
  const virtualizerRef = useRef(rowVirtualizer)
  virtualizerRef.current = rowVirtualizer
  useEffect(() => {
    clearLiveShifting()
    const rootEl = tableRootRef.current
    if (rootEl) rootEl.dataset.remeasuring = 'true'
    virtualizerRef.current.measure?.()
    if (typeof requestAnimationFrame === 'undefined') {
      if (rootEl) delete rootEl.dataset.remeasuring
      return
    }
    const frame = requestAnimationFrame(() => {
      if (rootEl) delete rootEl.dataset.remeasuring
    })
    return () => {
      cancelAnimationFrame(frame)
      if (rootEl) delete rootEl.dataset.remeasuring
    }
  }, [isMobile, rowHeight, card, clearLiveShifting])

  // 实时新行/终态转换动效通过 DOM 属性直接写入，不走 React state，避免整表重渲。
  useEffect(() => {
    if (!liveAnimationBus) return
    const activeCleanups = new Map<HTMLElement, () => void>()
    const pendingFrames = new Set<number>()
    const unsubscribe = liveAnimationBus.subscribe((meta) => {
      if (meta.enteredKeys.length > 0) {
        if (tableRootRef.current) {
          tableRootRef.current.dataset.liveShifting = 'true'
        }
        if (liveShiftTimerRef.current !== null) {
          clearTimeout(liveShiftTimerRef.current)
        }
        liveShiftTimerRef.current = setTimeout(() => {
          liveShiftTimerRef.current = null
          if (tableRootRef.current) {
            delete tableRootRef.current.dataset.liveShifting
          }
        }, 220)
      }
      const container = parentRef.current
      if (!container || typeof requestAnimationFrame === 'undefined') return
      const kindByKey = new Map<string, string>()
      for (const key of meta.enteredKeys) kindByKey.set(key, 'enter')
      for (const item of meta.settledKeys) kindByKey.set(item.key, item.kind)
      if (kindByKey.size === 0) return

      const frameId = requestAnimationFrame(() => {
        pendingFrames.delete(frameId)
        const rows = container.querySelectorAll<HTMLElement>('[data-logs-row]')
        rows.forEach((el) => {
          const key = el.dataset.rowKey
          if (!key) return
          const kind = kindByKey.get(key)
          if (!kind) return
          activeCleanups.get(el)?.()
          delete el.dataset.liveEnter
          // 触发一次属性写入以支持同键连续过渡（例如 enter -> settle）。
          el.dataset.liveEnter = kind

          let cleaned = false
          const clearAttr = () => {
            if (cleaned) return
            cleaned = true
            el.removeEventListener('animationend', onAnimationEnd)
            clearTimeout(fallbackTimer)
            if (activeCleanups.get(el) === clearAttr) {
              activeCleanups.delete(el)
            }
            if (el.dataset.liveEnter === kind) {
              delete el.dataset.liveEnter
            }
          }
          const onAnimationEnd = (event: AnimationEvent) => {
            // 仅响应外层 ::after 的 logs-live-flash 结束事件，忽略内层 160ms logs-live-enter 冒泡。
            if (event.animationName !== 'logs-live-flash') return
            clearAttr()
          }
          el.addEventListener('animationend', onAnimationEnd)
          const fallbackTimer = setTimeout(clearAttr, 1800)
          activeCleanups.set(el, clearAttr)
        })
      })
      pendingFrames.add(frameId)
    })
    return () => {
      unsubscribe()
      for (const id of pendingFrames) cancelAnimationFrame(id)
      pendingFrames.clear()
      for (const cleanup of [...activeCleanups.values()]) cleanup()
      activeCleanups.clear()
      clearLiveShifting()
    }
  }, [liveAnimationBus, parentRef, clearLiveShifting])

  // 屏幕阅读器播报「N 条新日志」计数，节流到 >=5s 一次。
  const [liveAnnouncement, setLiveAnnouncement] = useState('')
  const lastAnnouncementAtRef = useRef(0)
  useEffect(() => {
    if (livePendingCount <= 0) {
      setLiveAnnouncement('')
      return
    }
    const label =
      livePendingCount > 99 ? '99+ 条新日志' : `${livePendingCount} 条新日志`
    const now = Date.now()
    const remaining =
      LIVE_ANNOUNCEMENT_THROTTLE_MS - (now - lastAnnouncementAtRef.current)
    if (remaining <= 0) {
      lastAnnouncementAtRef.current = now
      setLiveAnnouncement(label)
      return
    }
    const timer = setTimeout(() => {
      lastAnnouncementAtRef.current = Date.now()
      setLiveAnnouncement(label)
    }, remaining)
    return () => clearTimeout(timer)
  }, [livePendingCount])

  // 后端在屏蔽类 / 错误类的 JS 后过滤扫到上限时会回一页空数据但 hasMore=true：
  // 这时虚拟列表里没有新行可触发「接近末尾」，需要主动接着拉。
  useEffect(() => {
    if (canAutoFetch && lastPageEmpty && !isFetchingNextPage)
      void fetchNextPage()
  }, [
    canAutoFetch,
    lastPageEmpty,
    isFetchingNextPage,
    fetchNextPage,
    pageCount,
  ])

  const filtersKey = JSON.stringify(filters)
  const filtersRef = useRef(filters)
  filtersRef.current = filters
  const queryKeyRef = useRef(batchQueryOptions.queryKey)
  queryKeyRef.current = batchQueryOptions.queryKey

  // 已加载多页（pages.length > 1）但用户滚回顶部时，仅后台静默拉取第 1 页并原地合并，
  // 彻底避免每次轮询串行重拉所有历史页造成 PG 查询放大。仅在明确轮询降级时运行。
  useEffect(() => {
    if (
      !queryClient ||
      !autoRefreshEnabled ||
      !pollingFallback ||
      isFetchNextPageError ||
      showScrollToTop ||
      pageCount <= 1 ||
      !(autoRefreshIntervalMs > 0)
    ) {
      return
    }
    let cancelled = false
    let refreshing = false
    const timer = window.setInterval(() => {
      if (
        cancelled ||
        refreshing ||
        scrolledDownRef.current ||
        !pollingFallbackRef.current
      )
        return
      if (
        typeof document !== 'undefined' &&
        document.visibilityState === 'hidden'
      ) {
        return
      }
      const state = queryClient.getQueryState(queryKeyRef.current)
      if (state && state.fetchStatus !== 'idle') return
      refreshing = true
      const targetKey = queryKeyRef.current
      void fetchUsageLogsPage(filtersRef.current, null)
        .then((freshFirstPage) => {
          // 已经发出的首页轮询也不能用 setQueryData 清掉翻页错误。
          if (
            cancelled ||
            queryClient.getQueryState(targetKey)?.status === 'error'
          )
            return
          queryClient.setQueryData(targetKey, (prev) =>
            mergeFirstUsageLogsPage(prev, freshFirstPage)
          )
        })
        .catch(() => {
          // 静默刷新失败不打断浏览，下个周期重试。
        })
        .finally(() => {
          refreshing = false
        })
    }, autoRefreshIntervalMs)
    return () => {
      cancelled = true
      window.clearInterval(timer)
    }
  }, [
    queryClient,
    autoRefreshEnabled,
    pollingFallback,
    isFetchNextPageError,
    showScrollToTop,
    pageCount,
    autoRefreshIntervalMs,
    filtersKey,
  ])

  const resetRef = useRef(resetScrollPosition)
  resetRef.current = resetScrollPosition
  useEffect(() => {
    resetRef.current()
  }, [filtersKey])

  const isHidden = useCallback(
    (column: LogsTableColumn) => hiddenColumns?.includes(column) ?? false,
    [hiddenColumns]
  )

  const visibleCols = useMemo(
    () =>
      LOGS_COLUMN_ORDER.filter(
        (col) =>
          col === 'time' ||
          col === 'model' ||
          col === 'endpoint' ||
          col === 'status' ||
          !isHidden(col)
      ),
    [isHidden]
  )

  const effectiveColumnWidths = draftColumnWidths ?? columnWidths

  const tableMinWidth = useMemo(
    () => computeTableMinWidth(visibleCols, effectiveColumnWidths),
    [visibleCols, effectiveColumnWidths]
  )

  const columnStyles = useMemo(() => {
    const styles = {} as Record<LogsColumnId, CSSProperties>
    for (const col of LOGS_COLUMN_ORDER) {
      styles[col] = getColumnLayoutStyle(col, effectiveColumnWidths)
    }
    return styles
  }, [effectiveColumnWidths])

  const handleResizePointerDown = useCallback(
    (col: LogsColumnId, event: ReactPointerEvent<HTMLDivElement>) => {
      if (event.button !== 0) return
      event.preventDefault()
      event.stopPropagation()
      resizeCleanupRef.current?.()

      const target = event.currentTarget
      const startWidth =
        target.parentElement?.getBoundingClientRect().width ||
        columnWidths?.[col] ||
        LOGS_COLUMN_SPECS[col].defaultWidth
      const startX = event.clientX
      const pointerId = event.pointerId
      const baseWidths: LogsColumnWidths = { ...(columnWidths ?? {}) }
      let latestWidth: number | null = null
      let rafId: number | null = null

      try {
        target.setPointerCapture?.(pointerId)
      } catch {
        // 某些测试或旧环境不支持 pointer capture。
      }
      setResizingCol(col)

      const flushDraftWidth = () => {
        rafId = null
        if (latestWidth === null) return
        setDraftColumnWidths({ ...baseWidths, [col]: latestWidth })
      }

      const onPointerMove = (moveEvent: PointerEvent) => {
        latestWidth = clampColumnWidth(
          col,
          startWidth + (moveEvent.clientX - startX)
        )
        if (typeof requestAnimationFrame === 'undefined') {
          flushDraftWidth()
          return
        }
        if (rafId === null) {
          rafId = requestAnimationFrame(flushDraftWidth)
        }
      }

      const cleanup = () => {
        window.removeEventListener('pointermove', onPointerMove)
        window.removeEventListener('pointerup', cleanup)
        window.removeEventListener('pointercancel', cleanup)
        if (rafId !== null) {
          cancelAnimationFrame(rafId)
          rafId = null
        }
        try {
          if (target.hasPointerCapture?.(pointerId)) {
            target.releasePointerCapture?.(pointerId)
          }
        } catch {
          // ignore
        }
        setDraftColumnWidths(null)
        setResizingCol(null)
        resizeCleanupRef.current = null
        if (latestWidth !== null) {
          onColumnWidthChange?.(col, latestWidth)
        }
      }

      resizeCleanupRef.current = cleanup
      window.addEventListener('pointermove', onPointerMove)
      window.addEventListener('pointerup', cleanup)
      window.addEventListener('pointercancel', cleanup)
    },
    [columnWidths, onColumnWidthChange]
  )

  const handleResizeDoubleClick = useCallback(
    (col: LogsColumnId) => {
      onResetColumnWidth?.(col)
    },
    [onResetColumnWidth]
  )

  const handleResizeKeyDown = useCallback(
    (col: LogsColumnId, event: ReactKeyboardEvent<HTMLDivElement>) => {
      if (event.key === 'ArrowLeft' || event.key === 'ArrowRight') {
        event.preventDefault()
        event.stopPropagation()
        const measured =
          event.currentTarget.parentElement?.getBoundingClientRect().width || 0
        const currentWidth =
          columnWidths?.[col] ??
          (measured > 0 ? measured : LOGS_COLUMN_SPECS[col].defaultWidth)
        const delta = event.key === 'ArrowLeft' ? -16 : 16
        onColumnWidthChange?.(col, clampColumnWidth(col, currentWidth + delta))
        return
      }
      if (event.key === 'Backspace' || event.key === 'Enter') {
        event.preventDefault()
        event.stopPropagation()
        onResetColumnWidth?.(col)
      }
    },
    [columnWidths, onColumnWidthChange, onResetColumnWidth]
  )

  if (query.isLoading) {
    const skeletonRows = isMobile
      ? 8
      : Math.max(8, Math.round(600 / Math.max(rowHeight, 24)))
    const skeletonCols = isMobile ? 1 : visibleCols.length
    return (
      <div
        role='status'
        aria-busy='true'
        aria-label='正在加载日志'
        data-logs-table=''
        className={cn('p-3 sm:p-4', getLogsThemeClass(appearance.colorTheme))}
      >
        <TableSkeleton
          rows={skeletonRows}
          columns={skeletonCols}
          rowHeightClassName={isMobile ? 'h-12' : 'h-6'}
        />
      </div>
    )
  }
  const emptyListError = livePaginationError ?? query.error
  if (emptyListError && allLogs.length === 0) {
    return (
      <div
        role='alert'
        className='flex flex-col items-center justify-center gap-3 py-8 text-center'
      >
        <p className='text-sm text-destructive'>
          {emptyListError instanceof Error
            ? emptyListError.message
            : isFetchNextPageError
              ? '下一页加载失败'
              : '加载失败'}
        </p>
        <div className='flex items-center justify-center gap-2'>
          {typeof fetchNextPage === 'function' ||
          typeof refetch === 'function' ? (
            <Button
              type='button'
              variant='outline'
              size='sm'
              className='max-md:min-h-11'
              onClick={handleRetryLogs}
            >
              重试
            </Button>
          ) : null}
          {isFetchNextPageError ? (
            <Button
              type='button'
              variant='outline'
              size='sm'
              className='max-md:min-h-11'
              onClick={() =>
                void queryClient?.resetQueries({
                  queryKey: batchQueryOptions.queryKey,
                  exact: true,
                })
              }
            >
              刷新列表
            </Button>
          ) : null}
        </div>
      </div>
    )
  }
  if (!allLogs.length && !hasNextPage) {
    const hasActiveFilters = Object.entries(filters).some(
      ([key, value]) => key !== 'excludeErrorClass' && Boolean(value)
    )
    return (
      <div
        data-placeholder={isPlaceholderData ? 'true' : undefined}
        className={cn(
          'flex flex-col items-center justify-center gap-3 py-8 text-center text-muted-foreground',
          isPlaceholderData &&
            'opacity-60 transition-opacity duration-150 motion-reduce:transition-none'
        )}
      >
        {inFlightOnly ? (
          <span>现在没有进行中的请求</span>
        ) : hasActiveFilters ? (
          <>
            <span>没有符合当前筛选条件的日志</span>
            {onClearFilters ? (
              <Button
                type='button'
                variant='outline'
                size='sm'
                className='max-md:min-h-11'
                onClick={onClearFilters}
              >
                清除筛选
              </Button>
            ) : null}
          </>
        ) : liveStatus === 'live' ? (
          <span className='inline-flex items-center gap-2'>
            <span
              aria-hidden='true'
              className='inline-flex h-2 w-2 rounded-full bg-[color:var(--status-ok)]'
            />
            <span>暂无日志 · 实时监听中</span>
          </span>
        ) : (
          <span>本次查询未返回日志</span>
        )}
      </div>
    )
  }
  if (!allLogs.length && hasNextPage) {
    return (
      <div
        role='status'
        data-placeholder={isPlaceholderData ? 'true' : undefined}
        className={cn(
          'flex items-center justify-center py-12 text-muted-foreground',
          isPlaceholderData &&
            'opacity-60 transition-opacity duration-150 motion-reduce:transition-none'
        )}
      >
        <Loader2 className='h-6 w-6 animate-spin motion-reduce:animate-none' />
        <span className='ml-2'>正在查找符合条件的日志…</span>
      </div>
    )
  }

  const hasPendingLiveRows = livePendingCount > 0
  const pendingLogsLabel =
    livePendingCount > 99 ? '99+ 条新日志' : `${livePendingCount} 条新日志`
  const isScrolledAway = showScrollToTop || liveScrolledPastHalfRow
  const showStickyPendingBanner = hasPendingLiveRows && !isScrolledAway
  const showFixedPendingButton = hasPendingLiveRows && isScrolledAway
  const showFixedScrollTopButton =
    !hideScrollToTop && !hasPendingLiveRows && showScrollToTop

  return (
    <div
      ref={tableRootRef}
      data-logs-table=''
      data-logs-font-size={appearance.fontSize}
      data-resizing={resizingCol ? 'true' : undefined}
      data-placeholder={isPlaceholderData ? 'true' : undefined}
      data-layout={isMobile ? 'mobile-cards' : 'table'}
      className={cn(
        'space-y-2 md:space-y-4',
        getLogsThemeClass(appearance.colorTheme)
      )}
    >
      {hideStatusBar ? null : (
        <div className='flex flex-wrap items-center justify-between gap-2 px-3 pt-2 text-xs text-muted-foreground/70'>
          <div className='flex items-center gap-2'>
            <span>已加载 {allLogs.length} 条记录</span>
            {isMobile ? (
              <button
                type='button'
                onClick={toggleTimeMode}
                className='cursor-pointer rounded border border-border/60 px-1.5 py-0.5 text-[11px] text-muted-foreground hover:text-foreground'
              >
                {timeMode === 'absolute' ? '时刻' : '时间'}
              </button>
            ) : null}
          </div>
          {isPlaceholderData ? (
            <span>更新中...</span>
          ) : isFetchingNextPage ? (
            <span className='flex items-center gap-1.5'>
              <Loader2 className='h-3 w-3 animate-spin motion-reduce:animate-none' />
              加载更多中...
            </span>
          ) : hasNextPage ? (
            <span>
              {lastPageEmpty ? '正在自动查找下一页…' : '向下滚动以继续查找'}
            </span>
          ) : allLogs.length > 0 ? (
            <span>已加载全部记录</span>
          ) : null}
        </div>
      )}
      {paginationError ? (
        <div
          role='alert'
          className='flex flex-wrap items-center justify-between gap-2 border-y border-destructive/20 bg-destructive/5 px-3 py-2 text-xs text-destructive'
        >
          <span>
            {isForwardPaginationError ? '加载更多失败：' : '刷新失败：'}
            {paginationError.message || '加载失败'}
          </span>
          <div className='flex items-center gap-1.5'>
            {typeof fetchNextPage === 'function' ||
            typeof query.refetch === 'function' ? (
              <Button
                type='button'
                variant='outline'
                size='sm'
                className='h-6 px-2 text-xs max-md:h-11'
                onClick={handleRetryLogs}
              >
                重试
              </Button>
            ) : null}
            {isFetchNextPageError ? (
              <Button
                type='button'
                variant='outline'
                size='sm'
                className='h-6 px-2 text-xs max-md:h-11'
                onClick={() =>
                  void queryClient?.resetQueries({
                    queryKey: batchQueryOptions.queryKey,
                    exact: true,
                  })
                }
              >
                刷新列表
              </Button>
            ) : null}
          </div>
        </div>
      ) : null}
      <div
        data-slot='logs-table-frame'
        className={cn(
          'flex flex-col',
          isMobile
            ? 'h-[min(65dvh,600px)] sm:h-[600px]'
            : 'h-[calc(min(65dvh,600px)+2rem)] sm:h-[632px]',
          bodyClassName
        )}
      >
        {showStickyPendingBanner ? (
          <div
            data-slot='live-pending-banner'
            className='flex shrink-0 justify-center border-b border-border/50 py-1.5'
          >
            <Button
              type='button'
              variant='default'
              size='sm'
              className='shadow-md active:scale-[0.98] motion-reduce:active:scale-100'
              onClick={onLiveFlush}
            >
              <ArrowUp className='mr-1 h-4 w-4' aria-hidden='true' />
              {pendingLogsLabel}
            </Button>
          </div>
        ) : null}
        <div
          data-logs-focus-anchor=''
          tabIndex={isMobile ? -1 : 0}
          role={isMobile ? undefined : 'region'}
          aria-label={isMobile ? undefined : '请求日志表格'}
          className={cn(
            'min-h-0 flex-1',
            isMobile
              ? 'flex flex-col'
              : `overflow-x-auto overflow-y-hidden focus-visible:ring-inset ${FOCUS_RING}`,
            isPlaceholderData &&
              'opacity-60 transition-opacity duration-150 motion-reduce:transition-none'
          )}
        >
          <div
            style={isMobile ? undefined : { minWidth: `${tableMinWidth}px` }}
            role={isMobile ? undefined : 'table'}
            aria-rowcount={isMobile ? undefined : allLogs.length + 1}
            aria-colcount={isMobile ? undefined : visibleCols.length}
            className='flex h-full flex-col'
          >
            {/* Same scrollbar gutter as the body below so flex columns resolve to the same widths. */}
            {isMobile ? null : (
              <div
                data-logs-header=''
                role='rowgroup'
                className='sticky top-0 z-10 shrink-0 [scrollbar-gutter:stable] overflow-y-hidden border-b'
              >
                <div
                  role='row'
                  aria-rowindex={1}
                  className='logs-text-meta flex h-8 items-center font-medium tracking-wide'
                >
                  <HeadCell
                    col='time'
                    style={columnStyles.time}
                    className='pr-1.5 pl-3'
                    title={
                      timeMode === 'relative'
                        ? '当前相对时间，点击切换为精确时刻 (HH:mm:ss)'
                        : '当前精确时刻，点击切换为相对时间'
                    }
                    isResizing={resizingCol === 'time'}
                    onResizePointerDown={handleResizePointerDown}
                    onResizeDoubleClick={handleResizeDoubleClick}
                    onResizeKeyDown={handleResizeKeyDown}
                  >
                    <button
                      type='button'
                      onClick={toggleTimeMode}
                      title={
                        timeMode === 'relative'
                          ? '当前相对时间，点击切换为精确时刻 (HH:mm:ss)'
                          : '当前精确时刻，点击切换为相对时间'
                      }
                      className='cursor-pointer hover:text-foreground'
                    >
                      {timeMode === 'absolute' ? '时刻' : '时间'}
                    </button>
                  </HeadCell>
                  {isHidden('user') ? null : (
                    <HeadCell
                      col='user'
                      style={columnStyles.user}
                      isResizing={resizingCol === 'user'}
                      onResizePointerDown={handleResizePointerDown}
                      onResizeDoubleClick={handleResizeDoubleClick}
                      onResizeKeyDown={handleResizeKeyDown}
                    >
                      用户
                    </HeadCell>
                  )}
                  {isHidden('key') ? null : (
                    <HeadCell
                      col='key'
                      style={columnStyles.key}
                      isResizing={resizingCol === 'key'}
                      onResizePointerDown={handleResizePointerDown}
                      onResizeDoubleClick={handleResizeDoubleClick}
                      onResizeKeyDown={handleResizeKeyDown}
                    >
                      密钥
                    </HeadCell>
                  )}
                  {isHidden('sessionId') ? null : (
                    <HeadCell
                      col='sessionId'
                      style={columnStyles.sessionId}
                      title='实际发往上游的会话 id'
                      isResizing={resizingCol === 'sessionId'}
                      onResizePointerDown={handleResizePointerDown}
                      onResizeDoubleClick={handleResizeDoubleClick}
                      onResizeKeyDown={handleResizeKeyDown}
                    >
                      出站 Session
                    </HeadCell>
                  )}
                  {isHidden('ip') ? null : (
                    <HeadCell
                      col='ip'
                      style={columnStyles.ip}
                      isResizing={resizingCol === 'ip'}
                      onResizePointerDown={handleResizePointerDown}
                      onResizeDoubleClick={handleResizeDoubleClick}
                      onResizeKeyDown={handleResizeKeyDown}
                    >
                      IP
                    </HeadCell>
                  )}
                  {isHidden('provider') ? null : (
                    <HeadCell
                      col='provider'
                      style={columnStyles.provider}
                      isResizing={resizingCol === 'provider'}
                      onResizePointerDown={handleResizePointerDown}
                      onResizeDoubleClick={handleResizeDoubleClick}
                      onResizeKeyDown={handleResizeKeyDown}
                    >
                      虚拟机
                    </HeadCell>
                  )}
                  <HeadCell
                    col='model'
                    style={columnStyles.model}
                    isResizing={resizingCol === 'model'}
                    onResizePointerDown={handleResizePointerDown}
                    onResizeDoubleClick={handleResizeDoubleClick}
                    onResizeKeyDown={handleResizeKeyDown}
                  >
                    计费模型
                  </HeadCell>
                  <HeadCell
                    col='endpoint'
                    style={columnStyles.endpoint}
                    title={ENDPOINT_COLUMN_HINT}
                    isResizing={resizingCol === 'endpoint'}
                    onResizePointerDown={handleResizePointerDown}
                    onResizeDoubleClick={handleResizeDoubleClick}
                    onResizeKeyDown={handleResizeKeyDown}
                  >
                    <EndpointHeadLabel />
                  </HeadCell>
                  {isHidden('reasoningEffort') ? null : (
                    <HeadCell
                      col='reasoningEffort'
                      style={columnStyles.reasoningEffort}
                      title='思考强度（传入与实际不一致时显示 传入/实际，含模型缺省）'
                      isResizing={resizingCol === 'reasoningEffort'}
                      onResizePointerDown={handleResizePointerDown}
                      onResizeDoubleClick={handleResizeDoubleClick}
                      onResizeKeyDown={handleResizeKeyDown}
                    >
                      思考强度
                    </HeadCell>
                  )}
                  {isHidden('tokens') ? null : (
                    <HeadCell
                      col='tokens'
                      style={columnStyles.tokens}
                      className='text-right'
                      isResizing={resizingCol === 'tokens'}
                      onResizePointerDown={handleResizePointerDown}
                      onResizeDoubleClick={handleResizeDoubleClick}
                      onResizeKeyDown={handleResizeKeyDown}
                    >
                      Tokens
                    </HeadCell>
                  )}
                  {isHidden('cache') ? null : (
                    <HeadCell
                      col='cache'
                      style={columnStyles.cache}
                      className='text-right'
                      isResizing={resizingCol === 'cache'}
                      onResizePointerDown={handleResizePointerDown}
                      onResizeDoubleClick={handleResizeDoubleClick}
                      onResizeKeyDown={handleResizeKeyDown}
                    >
                      缓存
                    </HeadCell>
                  )}
                  {isHidden('cost') ? null : (
                    <HeadCell
                      col='cost'
                      style={columnStyles.cost}
                      className='text-right'
                      isResizing={resizingCol === 'cost'}
                      onResizePointerDown={handleResizePointerDown}
                      onResizeDoubleClick={handleResizeDoubleClick}
                      onResizeKeyDown={handleResizeKeyDown}
                    >
                      成本
                    </HeadCell>
                  )}
                  {isHidden('performance') ? null : (
                    <HeadCell
                      col='performance'
                      style={columnStyles.performance}
                      className='text-right'
                      isResizing={resizingCol === 'performance'}
                      onResizePointerDown={handleResizePointerDown}
                      onResizeDoubleClick={handleResizeDoubleClick}
                      onResizeKeyDown={handleResizeKeyDown}
                    >
                      性能
                    </HeadCell>
                  )}
                  <HeadCell
                    col='status'
                    style={columnStyles.status}
                    className='pr-3 pl-1.5'
                    isResizing={resizingCol === 'status'}
                    onResizePointerDown={handleResizePointerDown}
                    onResizeDoubleClick={handleResizeDoubleClick}
                    onResizeKeyDown={handleResizeKeyDown}
                  >
                    状态
                  </HeadCell>
                </div>
              </div>
            )}
            <div
              ref={scrollContainerCallbackRef}
              className={cn(
                'min-h-0 flex-1 scroll-pb-14 overscroll-y-auto',
                isMobile
                  ? 'overflow-x-hidden overflow-y-auto'
                  : '[scrollbar-gutter:stable] overflow-auto'
              )}
              onScroll={handleTableScroll}
            >
              <div
                role={isMobile ? 'list' : 'rowgroup'}
                aria-label={isMobile ? '请求日志列表' : undefined}
                style={{
                  height: `${rowVirtualizer.getTotalSize()}px`,
                  width: '100%',
                  position: 'relative',
                }}
              >
                {virtualItems.map((virtualRow) => {
                  const row = allLogs[virtualRow.index]
                  const style = {
                    position: 'absolute',
                    top: 0,
                    left: 0,
                    width: '100%',
                    height: `${virtualRow.size}px`,
                    transform: `translateY(${virtualRow.start}px)`,
                  } as const
                  if (!row) {
                    return (
                      <div
                        key='loader'
                        style={style}
                        role={isMobile ? 'listitem' : 'row'}
                        className='flex items-center justify-center'
                      >
                        <div role={isMobile ? undefined : 'cell'}>
                          <Loader2 className='h-4 w-4 animate-spin text-muted-foreground motion-reduce:animate-none' />
                        </div>
                      </div>
                    )
                  }
                  const rowKey = logRowKey(row) || `row-${virtualRow.index}`
                  const inFlight = isInFlightLog(row)
                  const committedFail = isCommittedFailure(
                    row.statusCode,
                    row.finalState
                  )
                  const isFatalError =
                    !inFlight && row.statusCode != null && row.statusCode >= 500
                  const isWarnError =
                    !inFlight &&
                    !isFatalError &&
                    ((row.statusCode != null && row.statusCode >= 400) ||
                      committedFail)
                  const isNonBilling = isNonBillingEndpoint(row.endpoint)
                  return (
                    <div
                      key={rowKey}
                      style={style}
                      role={isMobile ? 'listitem' : 'row'}
                      aria-rowindex={
                        isMobile ? undefined : virtualRow.index + 2
                      }
                      data-logs-row=''
                      data-row-key={rowKey}
                      data-row-even={
                        virtualRow.index % 2 === 1 && !isNonBilling
                          ? 'true'
                          : undefined
                      }
                      data-in-flight={inFlight ? 'true' : undefined}
                      data-error-row={
                        isFatalError ? '5xx' : isWarnError ? 'warn' : undefined
                      }
                      className={cn(
                        'logs-text-body flex cursor-pointer items-center border-b outline-none focus-within:bg-accent/50',
                        inFlight && 'bg-sky-50/40 dark:bg-sky-950/20',
                        isFatalError && 'bg-[color:var(--status-bad-bg)]/35',
                        isWarnError && 'bg-[color:var(--status-warn-bg)]/35',
                        !inFlight &&
                          !isFatalError &&
                          !isWarnError &&
                          isNonBilling &&
                          'bg-muted/30 text-muted-foreground dark:bg-muted/15'
                      )}
                    >
                      <div
                        data-logs-row-inner=''
                        className='flex h-full w-full items-center'
                      >
                        {card ? (
                          card.render(row, timeMode)
                        ) : isMobile ? (
                          <MobileLogRow
                            row={row}
                            hidden={isHidden}
                            timeMode={timeMode}
                            onOpenDetail={onOpenDetail}
                          />
                        ) : (
                          <LogRow
                            row={row}
                            hidden={isHidden}
                            timeMode={timeMode}
                            columnStyles={columnStyles}
                            onOpenDetail={onOpenDetail}
                          />
                        )}
                      </div>
                    </div>
                  )
                })}
              </div>
            </div>
          </div>
        </div>
      </div>
      <span role='status' aria-live='polite' className='sr-only'>
        {liveAnnouncement}
      </span>
      {showFixedPendingButton ? (
        <Button
          type='button'
          variant='default'
          size='sm'
          className={cn(
            'fixed z-50 shadow-lg active:scale-[0.98] motion-reduce:active:scale-100',
            isMobile
              ? 'inset-x-4 bottom-[calc(1rem+var(--bottom-inset))]'
              : 'right-4 bottom-[max(1rem,env(safe-area-inset-bottom))] sm:right-8 sm:bottom-8'
          )}
          onClick={onLiveFlush}
        >
          <ArrowUp className='mr-1 h-4 w-4' aria-hidden='true' />
          {pendingLogsLabel}
        </Button>
      ) : showFixedScrollTopButton ? (
        <Button
          type='button'
          variant='outline'
          size='sm'
          className={cn(
            'fixed z-50 shadow-lg active:scale-[0.98] motion-reduce:active:scale-100',
            isMobile
              ? 'inset-x-4 bottom-[calc(1rem+var(--bottom-inset))] bg-background dark:bg-background'
              : 'right-4 bottom-[max(1rem,env(safe-area-inset-bottom))] sm:right-8 sm:bottom-8'
          )}
          onClick={scrollToTop}
        >
          <ArrowUp className='mr-1 h-4 w-4' aria-hidden='true' />
          回到顶部
        </Button>
      ) : null}
    </div>
  )
}
