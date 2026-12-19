import {
  memo,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useRef,
  useState,
  type CSSProperties,
  type KeyboardEvent as ReactKeyboardEvent,
  type PointerEvent as ReactPointerEvent,
  type ReactNode,
} from 'react'
import {
  QueryClientContext,
  useInfiniteQuery,
  type InfiniteData,
} from '@tanstack/react-query'
import type {
  UsageLogFilters,
  UsageLogRow,
  UsageLogsBatchResult,
} from '@/types/panel-usage-logs'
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
import type { LogsTableColumn } from './column-visibility'
import { CostTooltipContent } from './cost-tooltip'
import {
  LOG_FOCUS_RING as FOCUS_RING,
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

const SCROLL_TOP_THRESHOLD = 500
const TOP_REVEAL_SCROLL_THRESHOLD = 16
const TIME_MODE_STORAGE_KEY = 'kin.logs.time-mode'
const MAX_ENTER_ANIMATION_ROWS = 20
const ENTER_ANIMATION_CLEANUP_MS = 220
const EMPTY_KEY_SET: ReadonlySet<string> = new Set()

function collectTopUnseenKeys(
  logs: readonly UsageLogRow[],
  seenKeys: ReadonlySet<string>
): string[] {
  const keys: string[] = []
  for (const row of logs) {
    const key = logRowKey(row)
    if (!key) continue
    if (seenKeys.has(key)) break
    keys.push(key)
  }
  return keys
}

type UsageLogsBatchQueryKey = ReturnType<
  typeof usageLogsBatchQueryOptions
>['queryKey']

type HeadStateRef = {
  current: {
    epoch: number
    filtersKey: string
    firstPage: UsageLogsBatchResult | undefined
  }
}

function startUsageLogsHeadInterval({
  queryClient,
  queryKeyRef,
  filtersRef,
  filterKey,
  headStateRef,
  inFlightFiltersRef,
  intervalMs,
  shouldContinue,
  onPage,
}: {
  queryClient: NonNullable<React.ContextType<typeof QueryClientContext>>
  queryKeyRef: { current: UsageLogsBatchQueryKey }
  filtersRef: { current: UsageLogFilters }
  filterKey: string
  headStateRef: HeadStateRef
  inFlightFiltersRef: { current: Set<string> }
  intervalMs: number
  shouldContinue: () => boolean
  onPage: (
    freshFirstPage: UsageLogsBatchResult,
    targetKey: UsageLogsBatchQueryKey,
    probeEpoch: number,
    probeFirstPage: UsageLogsBatchResult | undefined
  ) => void
}) {
  let cancelled = false
  const timer = window.setInterval(() => {
    if (
      cancelled ||
      inFlightFiltersRef.current.has(filterKey) ||
      !shouldContinue()
    ) {
      return
    }
    if (
      typeof document !== 'undefined' &&
      document.visibilityState === 'hidden'
    ) {
      return
    }
    const state = queryClient.getQueryState(queryKeyRef.current)
    if (state && state.fetchStatus !== 'idle') return
    inFlightFiltersRef.current.add(filterKey)
    const targetKey = queryKeyRef.current
    const probeEpoch = headStateRef.current.epoch
    const probeFirstPage = headStateRef.current.firstPage
    void fetchUsageLogsPage(filtersRef.current, null)
      .then((freshFirstPage) => {
        if (
          cancelled ||
          !shouldContinue() ||
          probeEpoch !== headStateRef.current.epoch ||
          probeFirstPage !== headStateRef.current.firstPage
        ) {
          return
        }
        onPage(freshFirstPage, targetKey, probeEpoch, probeFirstPage)
      })
      .catch(() => {
        // 静默失败不打断阅读，下个周期重试。
      })
      .finally(() => {
        inFlightFiltersRef.current.delete(filterKey)
      })
  }, intervalMs)
  return () => {
    cancelled = true
    window.clearInterval(timer)
  }
}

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
  opts?: { tab?: DetailTab; chainIndex?: number; scrollToRedirect?: boolean }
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
  onClick: () => void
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

function rowInlineError(row: UsageLogRow, inFlight: boolean): string | null {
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
  onClick: () => void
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
  const openRow = () => onOpenDetail(row)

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
            onChainItemClick={(chainIndex) =>
              onOpenDetail(row, { tab: 'logic-trace', chainIndex })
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
          onRedirectClick={() => onOpenDetail(row, { scrollToRedirect: true })}
        />
      </div>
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
          {nonBilling || row.costUsd == null ? (
            '-'
          ) : (
            <TooltipButton
              align='end'
              onClick={openRow}
              buttonClassName={`inline-flex items-center gap-1 ${CELL_BTN}`}
              contentClassName='max-w-[320px] p-3'
              content={<CostTooltipContent row={row} />}
            >
              {formatCurrency(row.actualCostUsd ?? row.costUsd, 6)}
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
          className='logs-text-mono px-1.5 text-right font-mono'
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
              <span className='logs-text-meta truncate text-muted-foreground'>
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
                  onClick={() => onOpenDetail(row, { tab: 'logic-trace' })}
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
            onClick={() => onOpenDetail(row)}
          />
          {!inlineError && toolContinuations.length > 0 ? (
            <ToolContinuationsButton
              count={toolContinuations.length}
              onClick={() => onOpenDetail(row, { tab: 'logic-trace' })}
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
          <div className='relative z-10 max-w-[42%] shrink-0 overflow-hidden'>
            <ProviderCell
              row={row}
              onChainItemClick={(chainIndex) =>
                onOpenDetail(row, { tab: 'logic-trace', chainIndex })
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
        {nonBilling || row.costUsd == null ? null : (
          <span className='ml-auto inline-flex shrink-0 items-center gap-1 text-foreground/90'>
            {formatCurrency(row.actualCostUsd ?? row.costUsd, 4)}
            <CostBadges row={row} />
          </span>
        )}
      </div>
    </div>
  )
})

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
}) {
  const isMobile = useIsMobile()
  const rowHeights = getLogsRowHeights(appearance.fontSize)
  const rowHeight = isMobile ? rowHeights.mobile : rowHeights.desktop
  const scrolledDownRef = useRef(false)
  const [resizingCol, setResizingCol] = useState<LogsColumnId | null>(null)
  const resizeCleanupRef = useRef<(() => void) | null>(null)
  useEffect(() => {
    return () => {
      resizeCleanupRef.current?.()
    }
  }, [])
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
    shouldPoll: () => autoRefreshEnabled && !scrolledDownRef.current,
  })
  const query = useInfiniteQuery(batchQueryOptions)
  const {
    data,
    fetchNextPage,
    hasNextPage,
    isFetchingNextPage,
    isPlaceholderData,
  } = query
  const allLogs = useMemo(
    () => dedupeUsageLogs(data?.pages.flatMap((page) => page.logs) ?? []),
    [data]
  )
  const pages = data?.pages
  const pageCount = pages?.length ?? 0
  const lastPageEmpty =
    !!pages?.length && pages[pages.length - 1].logs.length === 0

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
    hasNextPage,
    isFetchingNextPage,
    fetchNextPage,
    estimateSize: () => rowHeight,
    overscan: 10,
    loadMoreThreshold: 5,
    scrollTopThreshold: SCROLL_TOP_THRESHOLD,
    getItemKey: (index) => {
      const row = allLogs[index]
      return (row && logRowKey(row)) || `loader-${index}`
    },
  })
  scrolledDownRef.current = showScrollToTop
  const virtualizerRef = useRef(rowVirtualizer)
  virtualizerRef.current = rowVirtualizer
  useEffect(() => {
    virtualizerRef.current.measure?.()
  }, [isMobile, rowHeight])

  // 后端在屏蔽类 / 错误类的 JS 后过滤扫到上限时会回一页空数据但 hasMore=true：
  // 这时虚拟列表里没有新行可触发「接近末尾」，需要主动接着拉。
  useEffect(() => {
    if (
      !isPlaceholderData &&
      lastPageEmpty &&
      hasNextPage &&
      !isFetchingNextPage
    )
      void fetchNextPage()
  }, [
    isPlaceholderData,
    lastPageEmpty,
    hasNextPage,
    isFetchingNextPage,
    fetchNextPage,
  ])

  const filtersKey = JSON.stringify(filters)
  const filtersRef = useRef(filters)
  filtersRef.current = filters
  const queryKeyRef = useRef(batchQueryOptions.queryKey)
  queryKeyRef.current = batchQueryOptions.queryKey

  const currentFirstPage = !isPlaceholderData ? pages?.[0] : undefined

  // 已加载多页且停在顶部时静默合并第 1 页；滚下浏览时按相同节拍探测顶部新日志并提示。
  const [pendingNewLogs, setPendingNewLogs] = useState<{
    snapshot: UsageLogsBatchResult
    count: number
    filtersKey: string
    epoch: number
    baseFirstPage: UsageLogsBatchResult | undefined
  } | null>(null)
  const pendingNewLogsRef = useRef(pendingNewLogs)
  pendingNewLogsRef.current = pendingNewLogs
  const filtersKeyRef = useRef(filtersKey)
  filtersKeyRef.current = filtersKey
  const autoRefreshRef = useRef(autoRefreshEnabled)
  autoRefreshRef.current = autoRefreshEnabled
  const headStateRef = useRef({
    epoch: 0,
    filtersKey,
    firstPage: currentFirstPage,
  })
  const inFlightHeadFiltersRef = useRef<Set<string>>(new Set())

  const cancelInFlightHeadPoll = useCallback(() => {
    if (!queryClient) return
    const state = queryClient.getQueryState(queryKeyRef.current)
    // 滚下时仅取消顶部自动轮询，保留在途翻页与数据清空后的显式刷新。
    if (
      state?.fetchStatus === 'fetching' &&
      !state.fetchMeta?.fetchMore &&
      state.data !== undefined
    ) {
      void queryClient.cancelQueries({
        queryKey: queryKeyRef.current,
        exact: true,
      })
    }
  }, [queryClient])

  const [enteringKeys, setEnteringKeys] =
    useState<ReadonlySet<string>>(EMPTY_KEY_SET)
  const [waitingEnterKeys, setWaitingEnterKeys] =
    useState<ReadonlySet<string>>(EMPTY_KEY_SET)
  const seenBaselineRef = useRef<{
    filtersKey: string
    initialized: boolean
    keys: Set<string>
  }>({ filtersKey, initialized: false, keys: new Set() })
  const pendingEnterRef = useRef<string[]>([])
  const deferredEnterRef = useRef<string[]>([])
  const pendingScrollRevealRef = useRef(false)
  const lastRevealScrollTopRef = useRef(0)
  const animCancelsRef = useRef<Set<() => void>>(new Set())
  const flushScheduledRef = useRef(false)

  const clearDeferredEnter = useCallback(() => {
    pendingScrollRevealRef.current = false
    deferredEnterRef.current = []
    setWaitingEnterKeys((prev) => (prev.size === 0 ? prev : EMPTY_KEY_SET))
  }, [])

  const clearEnterAnimations = useCallback(() => {
    for (const cancel of animCancelsRef.current) cancel()
    animCancelsRef.current.clear()
    flushScheduledRef.current = false
    pendingEnterRef.current = []
    clearDeferredEnter()
    setEnteringKeys((prev) => (prev.size === 0 ? prev : EMPTY_KEY_SET))
  }, [clearDeferredEnter])

  const startEnterCleanup = useCallback((batch: string[]) => {
    const timer = globalThis.setTimeout(() => {
      animCancelsRef.current.delete(cancelTimer)
      setEnteringKeys((prev) => {
        const next = new Set(prev)
        let changed = false
        for (const key of batch) {
          if (next.delete(key)) changed = true
        }
        return changed ? next : prev
      })
    }, ENTER_ANIMATION_CLEANUP_MS)
    const cancelTimer = () => globalThis.clearTimeout(timer)
    animCancelsRef.current.add(cancelTimer)
  }, [])

  const flushDeferredEnter = useCallback(() => {
    pendingScrollRevealRef.current = false
    const batch = deferredEnterRef.current.splice(0, MAX_ENTER_ANIMATION_ROWS)
    deferredEnterRef.current.length = 0
    setWaitingEnterKeys((prev) => (prev.size === 0 ? prev : EMPTY_KEY_SET))
    if (batch.length === 0) return
    setEnteringKeys((prev) => new Set([...prev, ...batch]))
    startEnterCleanup(batch)
  }, [startEnterCleanup])

  const onBodyScroll = useCallback(() => {
    handleScroll()
    const scrollTop = parentRef.current?.scrollTop ?? 0
    const isDown = scrollTop > SCROLL_TOP_THRESHOLD
    scrolledDownRef.current = isDown
    if (isDown) cancelInFlightHeadPoll()
    if (pendingScrollRevealRef.current) {
      if (scrollTop <= TOP_REVEAL_SCROLL_THRESHOLD) {
        flushDeferredEnter()
      } else if (scrollTop > lastRevealScrollTopRef.current + 12) {
        clearDeferredEnter()
      } else {
        lastRevealScrollTopRef.current = scrollTop
      }
    }
  }, [
    handleScroll,
    parentRef,
    cancelInFlightHeadPoll,
    flushDeferredEnter,
    clearDeferredEnter,
  ])

  const hasTableBody = !query.isLoading && !query.error && allLogs.length > 0
  useEffect(() => {
    const el = parentRef.current
    if (!el || !hasTableBody) return
    const onScrollEnd = () => {
      if (!pendingScrollRevealRef.current) return
      if (el.scrollTop <= TOP_REVEAL_SCROLL_THRESHOLD) {
        flushDeferredEnter()
      } else {
        clearDeferredEnter()
      }
    }
    el.addEventListener('scrollend', onScrollEnd)
    return () => el.removeEventListener('scrollend', onScrollEnd)
  }, [parentRef, hasTableBody, flushDeferredEnter, clearDeferredEnter])

  useEffect(() => {
    if (showScrollToTop) cancelInFlightHeadPoll()
  }, [showScrollToTop, cancelInFlightHeadPoll])

  const resetRef = useRef(resetScrollPosition)
  resetRef.current = resetScrollPosition

  const clearPendingNewLogs = useCallback(() => {
    pendingNewLogsRef.current = null
    setPendingNewLogs((prev) => (prev ? null : prev))
  }, [])

  // 同 key 重置或首页更新时作废旧快照与在途探测结果；仅追加历史尾页时保留首页基准与提示。
  useEffect(() => {
    const head = headStateRef.current
    if (head.filtersKey !== filtersKey || query.isLoading) {
      head.epoch += 1
      head.filtersKey = filtersKey
      head.firstPage = query.isLoading ? undefined : currentFirstPage
      clearPendingNewLogs()
      resetRef.current()
      return
    }
    if (!isPlaceholderData && head.firstPage !== currentFirstPage) {
      head.epoch += 1
      head.firstPage = currentFirstPage
      clearPendingNewLogs()
    }
  }, [
    filtersKey,
    query.isLoading,
    isPlaceholderData,
    currentFirstPage,
    clearPendingNewLogs,
  ])

  const commitFirstPage = useCallback(
    (targetKey: UsageLogsBatchQueryKey, snapshot: UsageLogsBatchResult) => {
      if (!queryClient) return
      // 取消在途翻页请求，防止旧 fetchNextPage 按旧首页快照覆盖刚合并的最新日志。
      if (queryClient.getQueryState(targetKey)?.fetchStatus === 'fetching') {
        void queryClient.cancelQueries({ queryKey: targetKey, exact: true })
      }
      queryClient.setQueryData(targetKey, (prev) =>
        mergeFirstUsageLogsPage(prev, snapshot)
      )
    },
    [queryClient]
  )

  const applyPendingNewLogs = useCallback(
    (shouldScrollTop: boolean) => {
      const pending = pendingNewLogsRef.current
      clearPendingNewLogs()
      const cachedFirstPage = queryClient?.getQueryData<
        InfiniteData<UsageLogsBatchResult>
      >(queryKeyRef.current)?.pages[0]
      if (
        pending &&
        pending.filtersKey === filtersKeyRef.current &&
        pending.epoch === headStateRef.current.epoch &&
        (!queryClient || cachedFirstPage === pending.baseFirstPage)
      ) {
        if (shouldScrollTop) scrollToTop()
        const scrollTop = parentRef.current?.scrollTop ?? 0
        if (parentRef.current && scrollTop > TOP_REVEAL_SCROLL_THRESHOLD) {
          pendingScrollRevealRef.current = true
          lastRevealScrollTopRef.current = scrollTop
        }
        commitFirstPage(queryKeyRef.current, pending.snapshot)
      } else if (shouldScrollTop) {
        scrollToTop()
      }
    },
    [clearPendingNewLogs, commitFirstPage, parentRef, queryClient, scrollToTop]
  )

  useEffect(() => {
    const pending = pendingNewLogsRef.current
    if (!pending) return
    if (
      !autoRefreshEnabled ||
      pending.filtersKey !== filtersKey ||
      pending.epoch !== headStateRef.current.epoch
    ) {
      clearPendingNewLogs()
      return
    }
    if (!showScrollToTop) applyPendingNewLogs(false)
  }, [
    showScrollToTop,
    autoRefreshEnabled,
    filtersKey,
    clearPendingNewLogs,
    applyPendingNewLogs,
  ])

  useEffect(() => clearEnterAnimations, [clearEnterAnimations])

  useEffect(() => {
    const baseline = seenBaselineRef.current
    if (baseline.filtersKey !== filtersKey || query.isLoading) {
      baseline.filtersKey = filtersKey
      baseline.initialized = false
      baseline.keys.clear()
      clearEnterAnimations()
      if (query.isLoading) return
    }
    if (isPlaceholderData || allLogs.length === 0) return

    const newTopKeys = baseline.initialized
      ? collectTopUnseenKeys(allLogs, baseline.keys)
      : []
    baseline.initialized = true
    for (const row of allLogs) {
      const key = logRowKey(row)
      if (key) baseline.keys.add(key)
    }
    if (newTopKeys.length === 0) return

    // 点击/手动回顶后在滚回顶部可见区前暂缓启动入场与清理计时，防止未挂载或中途过期。
    const el = parentRef.current
    if (
      pendingScrollRevealRef.current &&
      el &&
      el.scrollTop > TOP_REVEAL_SCROLL_THRESHOLD
    ) {
      deferredEnterRef.current = Array.from(
        new Set([...newTopKeys, ...deferredEnterRef.current])
      ).slice(0, MAX_ENTER_ANIMATION_ROWS)
      setWaitingEnterKeys(new Set(deferredEnterRef.current))
      return
    }
    pendingScrollRevealRef.current = false

    pendingEnterRef.current = Array.from(
      new Set([...newTopKeys, ...pendingEnterRef.current])
    ).slice(0, MAX_ENTER_ANIMATION_ROWS)

    if (flushScheduledRef.current) return
    flushScheduledRef.current = true

    let cancelFlush: () => void
    const flushBatch = () => {
      animCancelsRef.current.delete(cancelFlush)
      flushScheduledRef.current = false
      const batch = pendingEnterRef.current.splice(0, MAX_ENTER_ANIMATION_ROWS)
      pendingEnterRef.current.length = 0
      if (batch.length === 0) return

      setEnteringKeys((prev) => new Set([...prev, ...batch]))
      startEnterCleanup(batch)
    }

    if (typeof window !== 'undefined' && window.requestAnimationFrame) {
      const id = window.requestAnimationFrame(flushBatch)
      cancelFlush = () => window.cancelAnimationFrame(id)
    } else {
      const id = globalThis.setTimeout(flushBatch, 0)
      cancelFlush = () => globalThis.clearTimeout(id)
    }
    animCancelsRef.current.add(cancelFlush)
  }, [
    filtersKey,
    query.isLoading,
    isPlaceholderData,
    allLogs,
    clearEnterAnimations,
    parentRef,
    startEnterCleanup,
  ])

  const headIntervalMode = showScrollToTop
    ? 'probe'
    : pageCount > 1
      ? 'merge'
      : 'none'

  useEffect(() => {
    if (
      !queryClient ||
      !autoRefreshEnabled ||
      !(autoRefreshIntervalMs > 0) ||
      headIntervalMode === 'none'
    ) {
      return
    }
    const isProbe = headIntervalMode === 'probe'
    const probeFiltersKey = filtersKey
    return startUsageLogsHeadInterval({
      queryClient,
      queryKeyRef,
      filtersRef,
      filterKey: probeFiltersKey,
      headStateRef,
      inFlightFiltersRef: inFlightHeadFiltersRef,
      intervalMs: autoRefreshIntervalMs,
      shouldContinue: () =>
        autoRefreshRef.current &&
        filtersKeyRef.current === probeFiltersKey &&
        (isProbe ? scrolledDownRef.current : !scrolledDownRef.current),
      onPage: (freshFirstPage, targetKey, probeEpoch, probeFirstPage) => {
        if (!isProbe) {
          commitFirstPage(targetKey, freshFirstPage)
          return
        }
        const count = collectTopUnseenKeys(
          freshFirstPage.logs,
          seenBaselineRef.current.keys
        ).length
        const next =
          count > 0
            ? {
                snapshot: freshFirstPage,
                count,
                filtersKey: probeFiltersKey,
                epoch: probeEpoch,
                baseFirstPage: probeFirstPage,
              }
            : null
        pendingNewLogsRef.current = next
        setPendingNewLogs(next)
      },
    })
  }, [
    queryClient,
    autoRefreshEnabled,
    headIntervalMode,
    autoRefreshIntervalMs,
    filtersKey,
    commitFirstPage,
  ])

  const visiblePendingNewCount =
    showScrollToTop &&
    autoRefreshEnabled &&
    pendingNewLogs?.filtersKey === filtersKey
      ? pendingNewLogs.count
      : 0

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
          col === 'status' ||
          !isHidden(col)
      ),
    [isHidden]
  )

  const tableMinWidth = useMemo(
    () => computeTableMinWidth(visibleCols, columnWidths),
    [visibleCols, columnWidths]
  )

  const columnStyles = useMemo(() => {
    const styles = {} as Record<LogsColumnId, CSSProperties>
    for (const col of LOGS_COLUMN_ORDER) {
      styles[col] = getColumnLayoutStyle(col, columnWidths)
    }
    return styles
  }, [columnWidths])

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

      try {
        target.setPointerCapture?.(pointerId)
      } catch {
        // 某些测试或旧环境不支持 pointer capture。
      }
      setResizingCol(col)

      const onPointerMove = (moveEvent: PointerEvent) => {
        const nextWidth = clampColumnWidth(
          col,
          startWidth + (moveEvent.clientX - startX)
        )
        onColumnWidthChange?.(col, nextWidth)
      }

      const cleanup = () => {
        window.removeEventListener('pointermove', onPointerMove)
        window.removeEventListener('pointerup', cleanup)
        window.removeEventListener('pointercancel', cleanup)
        try {
          if (target.hasPointerCapture?.(pointerId)) {
            target.releasePointerCapture?.(pointerId)
          }
        } catch {
          // ignore
        }
        setResizingCol(null)
        resizeCleanupRef.current = null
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
    return (
      <div className='flex items-center justify-center py-12'>
        <Loader2 className='h-6 w-6 animate-spin text-muted-foreground motion-reduce:animate-none' />
        <span className='ml-2 text-muted-foreground'>加载中...</span>
      </div>
    )
  }
  if (query.error) {
    return (
      <div className='py-8 text-center text-destructive'>
        {query.error instanceof Error ? query.error.message : '加载失败'}
      </div>
    )
  }
  if (!allLogs.length && !hasNextPage) {
    return (
      <div
        data-placeholder={isPlaceholderData ? 'true' : undefined}
        className={cn(
          'py-8 text-center text-muted-foreground',
          isPlaceholderData &&
            'opacity-60 transition-opacity duration-150 motion-reduce:transition-none'
        )}
      >
        {Object.entries(filters).some(
          ([key, value]) => key !== 'excludeErrorClass' && Boolean(value)
        )
          ? '没有符合当前筛选条件的日志'
          : '本次查询未返回日志'}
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

  return (
    <div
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
      <div className='relative'>
        <div
          aria-live='polite'
          className={cn(
            'pointer-events-none absolute inset-x-0 z-20 flex justify-center px-3',
            isMobile ? 'top-2' : 'top-10'
          )}
        >
          {visiblePendingNewCount > 0 ? (
            <Button
              type='button'
              variant='outline'
              size='sm'
              data-new-logs-banner=''
              onClick={() => applyPendingNewLogs(true)}
              className='animate-log-row-enter pointer-events-auto rounded-full border-primary/40 bg-card text-xs shadow-md motion-reduce:animate-none'
            >
              <ArrowUp
                className='h-3.5 w-3.5 text-primary'
                aria-hidden='true'
              />
              <span className='field-count'>
                {visiblePendingNewCount} 条新日志
              </span>
            </Button>
          ) : null}
        </div>
        <div
          tabIndex={isMobile ? undefined : 0}
          role={isMobile ? undefined : 'region'}
          aria-label={isMobile ? undefined : '请求日志表格'}
          className={cn(
            !isMobile &&
              `overflow-x-auto focus-visible:ring-inset ${FOCUS_RING}`,
            isPlaceholderData &&
              'opacity-60 transition-opacity duration-150 motion-reduce:transition-none'
          )}
        >
          <div
            style={isMobile ? undefined : { minWidth: `${tableMinWidth}px` }}
            role={isMobile ? undefined : 'table'}
            aria-rowcount={isMobile ? undefined : allLogs.length + 1}
            aria-colcount={isMobile ? undefined : visibleCols.length}
          >
            {/* Same scrollbar gutter as the body below so flex columns resolve to the same widths. */}
            {isMobile ? null : (
              <div
                data-logs-header=''
                role='rowgroup'
                className='sticky top-0 z-10 [scrollbar-gutter:stable] overflow-y-hidden border-b'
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
              ref={parentRef}
              className={cn(
                isMobile
                  ? 'h-[min(65dvh,600px)] scroll-pb-14 overflow-x-hidden overflow-y-auto overscroll-y-auto sm:h-[600px]'
                  : 'h-[min(65dvh,600px)] scroll-pb-14 [scrollbar-gutter:stable] overflow-auto overscroll-y-auto sm:h-[600px]',
                bodyClassName
              )}
              onScroll={onBodyScroll}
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
                  const realRowKey = logRowKey(row)
                  const rowKey = realRowKey || `row-${virtualRow.index}`
                  const isWaitingEnter =
                    realRowKey !== '' && waitingEnterKeys.has(realRowKey)
                  const isEntering =
                    realRowKey !== '' && enteringKeys.has(realRowKey)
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
                    <div key={rowKey} style={style} role='presentation'>
                      <div
                        role={isMobile ? 'listitem' : 'row'}
                        aria-rowindex={
                          isMobile ? undefined : virtualRow.index + 2
                        }
                        data-logs-row=''
                        data-log-entering={isEntering ? 'true' : undefined}
                        data-row-even={
                          virtualRow.index % 2 === 1 && !isNonBilling
                            ? 'true'
                            : undefined
                        }
                        data-in-flight={inFlight ? 'true' : undefined}
                        data-error-row={
                          isFatalError
                            ? '5xx'
                            : isWarnError
                              ? 'warn'
                              : undefined
                        }
                        className={cn(
                          'logs-text-body relative flex h-full w-full cursor-pointer items-center border-b transition-colors outline-none focus-within:bg-accent/50',
                          isWaitingEnter &&
                            'opacity-0 motion-reduce:opacity-100',
                          isEntering && 'animate-log-row-enter',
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
                        {isMobile ? (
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
      {!hideScrollToTop && showScrollToTop ? (
        <Button
          type='button'
          variant='outline'
          size='sm'
          className='fixed right-4 bottom-[max(1rem,env(safe-area-inset-bottom))] z-50 shadow-lg sm:right-8 sm:bottom-8'
          onClick={scrollToTop}
        >
          <ArrowUp className='mr-1 h-4 w-4' />
          回到顶部
        </Button>
      ) : null}
    </div>
  )
}
