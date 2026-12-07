import {
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useRef,
  useState,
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
import type { LogsTableColumn } from './column-visibility'
import { CostTooltipContent } from './cost-tooltip'
import {
  ModelDisplayWithRedirect,
  StatusBadge,
  ThinkingEffortBadge,
  ThinkingEffortDisplay,
} from './log-cells'
import {
  clientSessionLabel,
  cacheWriteSplit,
  copyText,
  dedupeUsageLogs,
  displayInputTokens,
  hasFastMode,
  isCommittedFailure,
  isInFlightLog,
  logRowKey,
  resolveLiveMeta,
  resolveModelAuditDisplay,
} from './log-display'
import { ProviderCell } from './provider-chain-popover'
import {
  fetchUsageLogsPage,
  mergeFirstUsageLogsPage,
  usageLogsBatchQueryOptions,
} from './queries'
import { RelativeTime } from './relative-time'

const ROW_HEIGHT = 52
const MOBILE_ROW_HEIGHT = 88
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
  opts?: { tab?: DetailTab; chainIndex?: number; scrollToRedirect?: boolean }
) => void

const FAST_BADGE =
  'text-[10px] leading-tight px-1 bg-orange-50 text-orange-700 border-orange-200 dark:bg-orange-950/30 dark:text-orange-300 dark:border-orange-800'
const CONTEXT_1M_BADGE =
  'text-[10px] leading-tight px-1 bg-purple-50 text-purple-700 border-purple-200 dark:bg-purple-950/30 dark:text-purple-300 dark:border-purple-800'
const TTL_BADGE =
  'text-[10px] leading-tight px-1 bg-blue-50 text-blue-700 border-blue-200 dark:bg-blue-950/30 dark:text-blue-300 dark:border-blue-800'

function HeadCell({
  className,
  title,
  children,
}: {
  className: string
  title?: string
  children: string
}) {
  return (
    <div className={cn('truncate px-1.5', className)} title={title ?? children}>
      {children}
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

function LogRow({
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
  const clientSession = clientSessionLabel(row)
  const cache = cacheWriteSplit({
    total: row.cacheCreationInputTokens,
    fiveM: row.cacheCreation5mInputTokens,
    oneH: row.cacheCreation1hInputTokens,
    ttl: row.cacheTtlApplied,
  })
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
  const committedFail = isCommittedFailure(row.statusCode, row.finalState)
  const isErrorRow =
    !inFlight &&
    ((row.statusCode != null && row.statusCode >= 400) || committedFail)
  const inlineError = isErrorRow ? row.errorLabel || row.errorCode : null
  const toolContinuations = row.toolContinuations ?? []
  const mergedToolNames = Array.from(
    new Set(toolContinuations.flatMap((c) => c.tools).filter(Boolean))
  )
  const mergedToolDurationMs = toolContinuations.reduce(
    (sum, c) =>
      sum + (c.durationMs != null && c.durationMs > 0 ? c.durationMs : 0),
    0
  )

  return (
    <>
      <div className='min-w-[68px] flex-[0.65] truncate pr-1.5 pl-3 font-mono text-xs'>
        <RelativeTime date={row.createdAt} mode={timeMode} fallback='-' />
      </div>
      {hidden('user') ? null : (
        <div
          className='min-w-[50px] flex-[0.8] truncate px-1.5 text-sm'
          title={row.userName ?? undefined}
        >
          {row.userName || '-'}
        </div>
      )}
      {hidden('key') ? null : (
        <div
          className='min-w-[50px] flex-[0.6] truncate px-1.5 font-mono text-xs'
          title={row.keyName ?? undefined}
        >
          {row.keyName || '-'}
        </div>
      )}
      {hidden('sessionId') ? null : (
        <div className='min-w-[80px] flex-[0.8] px-1.5'>
          {row.sessionId ? (
            <Tooltip delayDuration={300}>
              <TooltipTrigger asChild>
                <button
                  type='button'
                  className='w-full cursor-pointer truncate text-left font-mono text-xs hover:underline'
                  onClick={() => row.sessionId && void copyText(row.sessionId)}
                >
                  {row.sessionId}
                </button>
              </TooltipTrigger>
              <TooltipContent side='bottom' className='max-w-[500px] space-y-1'>
                <span className='block font-mono text-xs break-all'>
                  出站 {row.sessionId}
                </span>
                {clientSession && clientSession !== row.sessionId ? (
                  <span className='block font-mono text-xs break-all opacity-70'>
                    客户端 {clientSession}
                  </span>
                ) : null}
              </TooltipContent>
            </Tooltip>
          ) : (
            <span className='font-mono text-xs text-muted-foreground'>-</span>
          )}
        </div>
      )}
      {hidden('ip') ? null : (
        <div className='min-w-[90px] flex-[0.8] overflow-hidden px-1.5'>
          {row.clientIp ? (
            <button
              type='button'
              title='点击复制'
              className='block w-full max-w-full min-w-0 cursor-pointer truncate text-left font-mono text-xs hover:underline'
              onClick={() => row.clientIp && void copyText(row.clientIp)}
            >
              {row.clientIp}
            </button>
          ) : (
            <span className='block font-mono text-xs text-muted-foreground'>
              —
            </span>
          )}
        </div>
      )}
      {hidden('provider') ? null : (
        <div className='min-w-[100px] flex-[1.5] px-1.5'>
          <ProviderCell
            row={row}
            onChainItemClick={(chainIndex) =>
              onOpenDetail(row, { tab: 'logic-trace', chainIndex })
            }
          />
        </div>
      )}
      <div className='min-w-[100px] flex-[1.3] px-1.5 font-mono text-xs'>
        <Tooltip>
          <TooltipTrigger asChild>
            <div className='flex min-w-0 cursor-help items-center gap-1 truncate'>
              <ModelDisplayWithRedirect
                row={row}
                onRedirectClick={() =>
                  onOpenDetail(row, { scrollToRedirect: true })
                }
              />
            </div>
          </TooltipTrigger>
          <TooltipContent>
            <p className='text-xs'>{row.originalModel || row.model || '-'}</p>
          </TooltipContent>
        </Tooltip>
      </div>
      {hidden('reasoningEffort') ? null : (
        <div className='relative z-20 min-w-[64px] flex-[0.6] overflow-visible px-1.5 font-mono text-xs'>
          <ThinkingEffortDisplay effort={row.reasoningEffort} />
        </div>
      )}
      {hidden('tokens') ? null : (
        <div className='min-w-[74px] flex-[0.7] px-1.5 text-right font-mono text-xs'>
          {hidePendingTokens ? (
            <span className='text-muted-foreground'>-</span>
          ) : (
            <Tooltip delayDuration={250}>
              <TooltipTrigger asChild>
                <div className='flex cursor-help flex-col items-end leading-tight tabular-nums'>
                  <span>
                    <span className='mr-0.5 text-[10px] text-muted-foreground/75'>
                      ↑
                    </span>
                    {formatTokenAmount(effectiveInputTokens)}
                  </span>
                  <span className='text-muted-foreground'>
                    <span className='mr-0.5 text-[10px] opacity-75'>↓</span>
                    {formatTokenAmount(row.outputTokens)}
                  </span>
                </div>
              </TooltipTrigger>
              <TooltipContent align='end' className='space-y-1 text-xs'>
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
                        缓存读取: {formatTokenAmount(row.cacheReadInputTokens)}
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
              </TooltipContent>
            </Tooltip>
          )}
        </div>
      )}
      {hidden('cache') ? null : (
        <div className='min-w-[78px] flex-[0.8] px-1.5 text-right font-mono text-xs'>
          {hidePendingCache ? (
            <span className='text-muted-foreground'>-</span>
          ) : (
            <Tooltip delayDuration={250}>
              <TooltipTrigger asChild>
                <div className='flex cursor-help flex-col items-end leading-tight tabular-nums'>
                  <div className='flex w-full items-center gap-1'>
                    {row.cacheTtlApplied ? (
                      <Badge variant='outline' className={TTL_BADGE}>
                        {row.cacheTtlApplied}
                      </Badge>
                    ) : null}
                    <span className='ml-auto'>
                      <span className='mr-0.5 font-sans text-[10px] text-muted-foreground/75'>
                        写
                      </span>
                      {formatTokenAmount(row.cacheCreationInputTokens ?? 0)}
                    </span>
                  </div>
                  <span className='text-muted-foreground'>
                    <span className='mr-0.5 font-sans text-[10px] opacity-75'>
                      读
                    </span>
                    {formatTokenAmount(row.cacheReadInputTokens)}
                  </span>
                </div>
              </TooltipTrigger>
              <TooltipContent align='end' className='space-y-1 text-xs'>
                <div className='font-medium'>缓存写入</div>
                <div className='pl-2'>5m: {formatTokenAmount(cache.fiveM)}</div>
                <div className='pl-2'>1h: {formatTokenAmount(cache.oneH)}</div>
                <div className='mt-1 font-medium'>缓存读取</div>
                <div className='pl-2'>
                  {formatTokenAmount(row.cacheReadInputTokens)}
                </div>
              </TooltipContent>
            </Tooltip>
          )}
        </div>
      )}
      {hidden('cost') ? null : (
        <div className='min-w-[50px] flex-[0.6] px-1.5 text-right font-mono text-xs'>
          {nonBilling || row.costUsd == null ? (
            '-'
          ) : (
            <Tooltip delayDuration={250}>
              <TooltipTrigger asChild>
                <span className='inline-flex cursor-help items-center gap-1'>
                  {formatCurrency(row.actualCostUsd ?? row.costUsd, 6)}
                  <CostBadges row={row} />
                </span>
              </TooltipTrigger>
              <TooltipContent align='end' className='max-w-[320px] p-3'>
                <CostTooltipContent row={row} />
              </TooltipContent>
            </Tooltip>
          )}
        </div>
      )}
      {hidden('performance') ? null : (
        <div className='min-w-[92px] flex-[0.85] px-1.5 text-right font-mono text-xs'>
          <Tooltip delayDuration={250}>
            <TooltipTrigger asChild>
              <div className='flex cursor-help flex-col items-end leading-tight tabular-nums'>
                {inFlight && live?.startedAtMs != null ? (
                  <LiveElapsedDuration
                    startedAtMs={live.startedAtMs}
                    fallbackDurationMs={row.durationMs}
                  />
                ) : (
                  <span>{formatDuration(row.durationMs)}</span>
                )}
                {(effectiveTtftMs != null && effectiveTtftMs > 0) ||
                showRate ? (
                  <span className='truncate text-[11px] text-muted-foreground'>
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
              </div>
            </TooltipTrigger>
            <TooltipContent align='end' className='space-y-1 text-xs'>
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
                <div>首字节时间（TTFB）: {formatDuration(row.firstByteMs)}</div>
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
            </TooltipContent>
          </Tooltip>
        </div>
      )}
      <div className='min-w-[96px] flex-[0.95] truncate pr-3 pl-1.5'>
        <Button
          type='button'
          variant='ghost'
          className='h-auto max-w-full p-0 font-normal hover:bg-transparent'
          onClick={() => onOpenDetail(row)}
        >
          <span className='flex max-w-full items-center gap-1.5'>
            <StatusBadge
              statusCode={row.statusCode}
              finalState={row.finalState}
              errorCode={row.errorCode}
              errorLabel={row.errorLabel}
              inFlight={inFlight}
              livePhase={live?.phase}
              attemptCount={live?.attemptCount}
            />
            {inlineError ? (
              <span
                className='min-w-0 truncate text-[11px] font-medium text-muted-foreground'
                title={inlineError}
              >
                {inlineError}
              </span>
            ) : toolContinuations.length > 0 ? (
              <Tooltip delayDuration={250}>
                <TooltipTrigger asChild>
                  <Badge
                    variant='outline'
                    data-slot='tool-continuations-badge'
                    className='shrink-0 cursor-pointer border-cyan-300 bg-cyan-50 px-1.5 py-0 text-[10px] leading-tight text-cyan-800 hover:bg-cyan-100 dark:border-cyan-800 dark:bg-cyan-950/30 dark:text-cyan-300 dark:hover:bg-cyan-950/50'
                    onClick={(event) => {
                      event.stopPropagation()
                      onOpenDetail(row, { tab: 'logic-trace' })
                    }}
                  >
                    工具续接 ×{toolContinuations.length}
                  </Badge>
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
          </span>
        </Button>
      </div>
    </>
  )
}

/** 手机端（<md）紧凑 3 行日志卡片行，复用同一虚拟列表数据源与点击详情回调。 */
function MobileLogRow({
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
  const committedFail = isCommittedFailure(row.statusCode, row.finalState)
  const isErrorRow =
    !inFlight &&
    ((row.statusCode != null && row.statusCode >= 400) || committedFail)
  const inlineError = isErrorRow ? row.errorLabel || row.errorCode : null
  const toolContinuations = row.toolContinuations ?? []

  return (
    <div
      data-slot='mobile-log-row'
      className='flex w-full min-w-0 flex-col justify-center gap-1 px-3 py-2'
    >
      <div className='flex min-w-0 items-center justify-between gap-2'>
        <div className='flex min-w-0 flex-1 items-center gap-1.5'>
          <StatusBadge
            statusCode={row.statusCode}
            finalState={row.finalState}
            errorCode={row.errorCode}
            errorLabel={row.errorLabel}
            inFlight={inFlight}
            livePhase={live?.phase}
            attemptCount={live?.attemptCount}
          />
          {inlineError ? (
            <span
              className='min-w-0 truncate text-[11px] font-medium text-muted-foreground'
              title={inlineError}
            >
              {inlineError}
            </span>
          ) : toolContinuations.length > 0 ? (
            <Badge
              variant='outline'
              data-slot='tool-continuations-badge'
              className='shrink-0 cursor-pointer border-cyan-300 bg-cyan-50 px-1.5 py-0 text-[10px] leading-tight text-cyan-800 dark:border-cyan-800 dark:bg-cyan-950/30 dark:text-cyan-300'
              onClick={(event) => {
                event.stopPropagation()
                onOpenDetail(row, { tab: 'logic-trace' })
              }}
            >
              工具续接 ×{toolContinuations.length}
            </Badge>
          ) : row.userName ? (
            <span className='min-w-0 truncate text-xs text-muted-foreground'>
              {row.userName}
            </span>
          ) : null}
        </div>
        <span className='shrink-0 font-mono text-[11px] text-muted-foreground tabular-nums'>
          <RelativeTime date={row.createdAt} mode={timeMode} fallback='-' />
        </span>
      </div>
      <div className='flex min-w-0 items-center justify-between gap-2'>
        <div className='flex min-w-0 flex-1 items-center gap-1.5 font-mono text-xs'>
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
          {row.reasoningEffort ? (
            <ThinkingEffortBadge effort={row.reasoningEffort} />
          ) : null}
        </div>
        {hidden('provider') ? null : (
          <div className='max-w-[42%] shrink-0 overflow-hidden'>
            <ProviderCell
              row={row}
              onChainItemClick={(chainIndex) =>
                onOpenDetail(row, { tab: 'logic-trace', chainIndex })
              }
            />
          </div>
        )}
      </div>
      <div className='flex min-w-0 items-center gap-2 font-mono text-[11px] text-muted-foreground tabular-nums'>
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
        {nonBilling || row.costUsd == null ? null : (
          <span className='ml-auto inline-flex shrink-0 items-center gap-1 text-foreground/90'>
            {formatCurrency(row.actualCostUsd ?? row.costUsd, 4)}
            <CostBadges row={row} />
          </span>
        )}
      </div>
    </div>
  )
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
  hideStatusBar = false,
  hideScrollToTop = false,
  bodyClassName,
  onOpenDetail,
}: {
  filters: UsageLogFilters
  autoRefreshEnabled: boolean
  autoRefreshIntervalMs?: number
  hiddenColumns?: readonly LogsTableColumn[]
  hideStatusBar?: boolean
  hideScrollToTop?: boolean
  bodyClassName?: string
  onOpenDetail: OpenDetail
}) {
  const isMobile = useIsMobile()
  const rowHeight = isMobile ? MOBILE_ROW_HEIGHT : ROW_HEIGHT
  const scrolledDownRef = useRef(false)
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
  const { data, fetchNextPage, hasNextPage, isFetchingNextPage } = query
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
  }, [isMobile])

  // 后端在屏蔽类 / 错误类的 JS 后过滤扫到上限时会回一页空数据但 hasMore=true：
  // 这时虚拟列表里没有新行可触发「接近末尾」，需要主动接着拉。
  useEffect(() => {
    if (lastPageEmpty && hasNextPage && !isFetchingNextPage)
      void fetchNextPage()
  }, [lastPageEmpty, hasNextPage, isFetchingNextPage, fetchNextPage])

  const filtersKey = JSON.stringify(filters)
  const filtersRef = useRef(filters)
  filtersRef.current = filters
  const queryKeyRef = useRef(batchQueryOptions.queryKey)
  queryKeyRef.current = batchQueryOptions.queryKey

  // 已加载多页（pages.length > 1）但用户滚回顶部时，仅后台静默拉取第 1 页并原地合并，
  // 彻底避免每次轮询串行重拉所有历史页造成 PG 查询放大。
  useEffect(() => {
    if (
      !queryClient ||
      !autoRefreshEnabled ||
      showScrollToTop ||
      pageCount <= 1 ||
      !(autoRefreshIntervalMs > 0)
    ) {
      return
    }
    let cancelled = false
    let refreshing = false
    const timer = window.setInterval(() => {
      if (cancelled || refreshing || scrolledDownRef.current) return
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
          if (cancelled) return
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

  if (query.isLoading) {
    return (
      <div className='flex items-center justify-center py-12'>
        <Loader2 className='h-6 w-6 animate-spin text-muted-foreground' />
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
      <div className='py-8 text-center text-muted-foreground'>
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
        className='flex items-center justify-center py-12 text-muted-foreground'
      >
        <Loader2 className='h-6 w-6 animate-spin' />
        <span className='ml-2'>正在查找符合条件的日志…</span>
      </div>
    )
  }

  return (
    <div
      data-layout={isMobile ? 'mobile-cards' : 'table'}
      className='space-y-2 md:space-y-4'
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
          {isFetchingNextPage ? (
            <span className='flex items-center gap-1.5'>
              <Loader2 className='h-3 w-3 animate-spin' />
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
      <div className={cn(!isMobile && 'overflow-x-auto overscroll-y-auto')}>
        <div className={cn(!isMobile && 'min-w-[900px]')}>
          {/* Same scrollbar gutter as the body below so flex columns resolve to the same widths. */}
          {isMobile ? null : (
            <div className='sticky top-0 z-10 [scrollbar-gutter:stable] overflow-y-hidden border-b bg-muted/30'>
              <div className='flex h-8 items-center text-[11px] font-medium tracking-wide text-muted-foreground/80'>
                <div className='min-w-[68px] flex-[0.65] truncate pr-1.5 pl-3'>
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
                </div>
                {isHidden('user') ? null : (
                  <HeadCell className='min-w-[50px] flex-[0.8]'>用户</HeadCell>
                )}
                {isHidden('key') ? null : (
                  <HeadCell className='min-w-[50px] flex-[0.6]'>密钥</HeadCell>
                )}
                {isHidden('sessionId') ? null : (
                  <HeadCell
                    className='min-w-[80px] flex-[0.8]'
                    title='实际发往上游的会话 id'
                  >
                    出站 Session
                  </HeadCell>
                )}
                {isHidden('ip') ? null : (
                  <HeadCell className='min-w-[90px] flex-[0.8]'>IP</HeadCell>
                )}
                {isHidden('provider') ? null : (
                  <HeadCell className='min-w-[100px] flex-[1.5]'>
                    虚拟机
                  </HeadCell>
                )}
                <HeadCell className='min-w-[100px] flex-[1.3]'>
                  计费模型
                </HeadCell>
                {isHidden('reasoningEffort') ? null : (
                  <HeadCell
                    className='min-w-[64px] flex-[0.6]'
                    title='发往槽位的思考强度，含模型缺省'
                  >
                    思考强度
                  </HeadCell>
                )}
                {isHidden('tokens') ? null : (
                  <HeadCell className='min-w-[74px] flex-[0.7] text-right'>
                    Tokens
                  </HeadCell>
                )}
                {isHidden('cache') ? null : (
                  <HeadCell className='min-w-[78px] flex-[0.8] text-right'>
                    缓存
                  </HeadCell>
                )}
                {isHidden('cost') ? null : (
                  <HeadCell className='min-w-[50px] flex-[0.6] text-right'>
                    成本
                  </HeadCell>
                )}
                {isHidden('performance') ? null : (
                  <HeadCell className='min-w-[92px] flex-[0.85] text-right'>
                    性能
                  </HeadCell>
                )}
                <HeadCell className='min-w-[96px] flex-[0.95] pr-3 pl-1.5'>
                  状态
                </HeadCell>
              </div>
            </div>
          )}
          <div
            ref={parentRef}
            className={cn(
              isMobile
                ? 'h-[min(65dvh,600px)] overflow-x-hidden overflow-y-auto overscroll-y-auto sm:h-[600px]'
                : 'h-[min(65dvh,600px)] [scrollbar-gutter:stable] overflow-auto overscroll-y-auto sm:h-[600px]',
              bodyClassName
            )}
            onScroll={handleScroll}
          >
            <div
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
                      className='flex items-center justify-center'
                    >
                      <Loader2 className='h-4 w-4 animate-spin text-muted-foreground' />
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
                return (
                  <div
                    key={rowKey}
                    style={style}
                    role='button'
                    tabIndex={0}
                    data-in-flight={inFlight ? 'true' : undefined}
                    data-error-row={
                      isFatalError ? '5xx' : isWarnError ? 'warn' : undefined
                    }
                    className={cn(
                      'flex cursor-pointer items-center border-b border-border/40 text-sm transition-colors outline-none hover:bg-accent/50 focus-visible:bg-accent/50',
                      inFlight && 'bg-sky-50/40 dark:bg-sky-950/20',
                      isFatalError && 'bg-[color:var(--status-bad-bg)]/35',
                      isWarnError && 'bg-[color:var(--status-warn-bg)]/35',
                      !inFlight &&
                        !isFatalError &&
                        !isWarnError &&
                        isNonBillingEndpoint(row.endpoint) &&
                        'bg-muted/30 text-muted-foreground dark:bg-muted/15'
                    )}
                    onClick={(event) => {
                      // Cells with their own action (copy, chain popover, redirect) keep it;
                      // clicks bubbling from portaled popovers are outside the row DOM.
                      const target = event.target as HTMLElement
                      if (!event.currentTarget.contains(target)) return
                      if (target.closest('button, a')) return
                      onOpenDetail(row)
                    }}
                    onKeyDown={(event) => {
                      if (event.target !== event.currentTarget) return
                      if (event.key !== 'Enter' && event.key !== ' ') return
                      event.preventDefault()
                      onOpenDetail(row)
                    }}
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
                        onOpenDetail={onOpenDetail}
                      />
                    )}
                  </div>
                )
              })}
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
