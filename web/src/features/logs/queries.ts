import {
  type InfiniteData,
  type QueryClient,
  infiniteQueryOptions,
  keepPreviousData,
  queryOptions,
} from '@tanstack/react-query'
import type { RequestLogDetailPayload } from '@/types/panel-logs'
import type { RequestLogStats } from '@/types/panel-overview'
import type {
  ActiveSessionsData,
  UsageLogCursor,
  UsageLogFilterOptions,
  UsageLogFilters,
  UsageLogSessionSuggestions,
  UsageLogsBatchResult,
  UsageLogsOverview,
  UsageLogsSummary,
} from '@/types/panel-usage-logs'
import { api } from '@/lib/api'
import { USAGE_LOGS_BATCH_SIZE, partitionFirstPageLogs } from './live-merge'
import { isInFlightLog, logRowKey } from './log-display'
import { usageLogFiltersQuery } from './search'

export { USAGE_LOGS_BATCH_SIZE } from './live-merge'

/** 滚动日志页全部查询的前缀：屏蔽集或手动刷新时，batch 重置回第 1 页、其余子查询失效。 */
export const USAGE_LOGS_QUERY_KEY = ['panel', 'usage-logs'] as const
export const USAGE_LOGS_BATCH_QUERY_KEY = [
  ...USAGE_LOGS_QUERY_KEY,
  'batch',
] as const

/**
 * 刷新滚动日志页查询：仅对无限列表 `batch` 调用 `resetQueries` 回到第 1 页，
 * 避免 TanStack Query 对已翻多页的 infinite query 串行重拉全部历史页；
 * 其余子 key（summary / overview / active-sessions / filter-options 等）保持 `invalidateQueries`。
 */
export function refreshUsageLogsQueries(qc: QueryClient) {
  return Promise.all([
    qc.resetQueries({ queryKey: USAGE_LOGS_BATCH_QUERY_KEY }),
    qc.invalidateQueries({
      queryKey: USAGE_LOGS_QUERY_KEY,
      predicate: (query) => query.queryKey[2] !== 'batch',
    }),
  ])
}
const MAX_MERGED_FIRST_PAGE_LOGS = USAGE_LOGS_BATCH_SIZE * 2
const USAGE_LOGS_FETCH_TIMEOUT_MS = 30_000

export async function fetchUsageLogsPage(
  filters: UsageLogFilters,
  pageParam: UsageLogCursor | null,
  signal?: AbortSignal
): Promise<UsageLogsBatchResult> {
  if (signal?.aborted) {
    throw new DOMException('Aborted', 'AbortError')
  }
  const qs = usageLogFiltersQuery(filters)
  qs.set('limit', String(USAGE_LOGS_BATCH_SIZE))
  if (pageParam) {
    qs.set('cursor_created_at', pageParam.createdAt)
    qs.set('cursor_id', pageParam.id)
  }
  const attemptAc = new AbortController()
  let timedOut = false
  const onOuterAbort = () => attemptAc.abort()
  signal?.addEventListener('abort', onOuterAbort, { once: true })
  const timeoutId = setTimeout(() => {
    timedOut = true
    attemptAc.abort()
  }, USAGE_LOGS_FETCH_TIMEOUT_MS)

  let result: UsageLogsBatchResult
  try {
    result = await api<UsageLogsBatchResult>(`/api/panel/usage-logs?${qs}`, {
      signal: attemptAc.signal,
    })
  } catch (err) {
    if (timedOut) {
      throw new DOMException('Request timed out', 'TimeoutError')
    }
    if (signal?.aborted) {
      throw new DOMException('Aborted', 'AbortError')
    }
    throw err
  } finally {
    clearTimeout(timeoutId)
    signal?.removeEventListener('abort', onOuterAbort)
  }
  if (timedOut) {
    throw new DOMException('Request timed out', 'TimeoutError')
  }
  if (signal?.aborted) {
    throw new DOMException('Aborted', 'AbortError')
  }
  if (!result || typeof result !== 'object' || !Array.isArray(result.logs)) {
    throw new Error('日志响应格式异常')
  }
  return result
}

/** 构造实时日志 SSE 端点路径：与列表共用筛选参数，不包含分页参数。 */
export function usageLogsStreamQuery(
  filters: UsageLogFilters,
  after?: string
): string {
  const qs = usageLogFiltersQuery(filters)
  if (after) qs.set('after', after)
  const suffix = qs.toString()
  return suffix
    ? `/api/panel/usage-logs/stream?${suffix}`
    : '/api/panel/usage-logs/stream'
}

/**
 * 将后台静默拉取到的第 1 页（无游标）合并进已缓存的无限列表，避免多页加载后
 * 滚回顶部轮询触发全量历史页级联重拉。
 */
export function mergeFirstUsageLogsPage<TPageParam = UsageLogCursor | null>(
  prev: InfiniteData<UsageLogsBatchResult, TPageParam> | undefined,
  freshFirstPage: UsageLogsBatchResult
): InfiniteData<UsageLogsBatchResult, TPageParam> {
  const partitionedFreshLogs = partitionFirstPageLogs(freshFirstPage.logs)
  const normalizedFreshFirstPage =
    partitionedFreshLogs === freshFirstPage.logs
      ? freshFirstPage
      : { ...freshFirstPage, logs: partitionedFreshLogs }

  if (!prev || prev.pages.length <= 1) {
    return {
      pages: [normalizedFreshFirstPage],
      pageParams: [null as TPageParam],
    }
  }
  // 后端错误类后过滤命中扫描上限返回空首页时，保留已加载页避免反复触发重扫。
  if (
    normalizedFreshFirstPage.logs.length === 0 &&
    normalizedFreshFirstPage.hasMore
  ) {
    return prev
  }
  const prevFirst = prev.pages[0]
  const freshKeys = new Set(
    normalizedFreshFirstPage.logs.map((row) => logRowKey(row)).filter(Boolean)
  )
  const prevSettledTailKeys = new Set(
    [...prevFirst.logs, ...(prev.pages[1]?.logs ?? [])]
      .filter((row) => !isInFlightLog(row))
      .map((row) => logRowKey(row))
      .filter(Boolean)
  )
  const hadSettledInFirst = prevFirst.logs.some((row) => !isInFlightLog(row))
  const hasOverlap = normalizedFreshFirstPage.logs.some((row) => {
    const key = logRowKey(row)
    return key !== '' && prevSettledTailKeys.has(key)
  })
  // 新日志超过一整页、首页已与后续缓存页断档时，直接重置为最新首页避免跳行/缺行。
  if (hadSettledInFirst && !hasOverlap) {
    return {
      pages: [normalizedFreshFirstPage],
      pageParams: [null as TPageParam],
    }
  }
  // 丢弃已不在最新首页中的旧在飞态（防残留），仅桥接被挤出最新 50 条的已终态旧行。
  const bumpedSettled = prevFirst.logs.filter((row) => {
    if (isInFlightLog(row)) return false
    const key = logRowKey(row)
    return !key || !freshKeys.has(key)
  })
  const mergedFirstLogs = partitionFirstPageLogs([
    ...normalizedFreshFirstPage.logs,
    ...bumpedSettled,
  ])
  if (mergedFirstLogs.length > MAX_MERGED_FIRST_PAGE_LOGS) {
    return {
      pages: [normalizedFreshFirstPage],
      pageParams: [null as TPageParam],
    }
  }
  return {
    pages: [
      {
        ...prevFirst,
        logs: mergedFirstLogs,
      },
      ...prev.pages.slice(1),
    ],
    pageParams: prev.pageParams,
  }
}

export function requestLogQueryOptions(id: string, enabled = true) {
  return queryOptions({
    queryKey: ['panel', 'request-log', id] as const,
    queryFn: async () => {
      const encoded = encodeURIComponent(id)
      const item = await api<RequestLogDetailPayload>(
        `/api/panel/request-logs/${encoded}`
      )
      return { item: item.item || item }
    },
    enabled,
  })
}

export function logStatsQueryOptions(since: string, refetchInterval?: number) {
  return queryOptions({
    queryKey: ['panel', 'request-logs-stats', since] as const,
    queryFn: () =>
      api<RequestLogStats>(
        `/api/panel/request-logs/stats?bucket=hour&since=${encodeURIComponent(since)}`
      ),
    ...(refetchInterval
      ? {
          refetchInterval,
          refetchIntervalInBackground: false,
          refetchOnWindowFocus: false,
        }
      : {}),
  })
}

/**
 * 键集游标无限列表。`shouldPoll` 由表格按滚动位置给出：用户往下翻时停止轮询；
 * 仅在单页状态下由 TanStack Query 原生 `refetchInterval` 驱动，已翻多页（`pages.length > 1`）
 * 滚回顶部时由表格只静默拉取第 1 页并原地合并，避免串行重拉全部历史页。
 */
export function usageLogsBatchQueryOptions({
  filters,
  pollMs,
  shouldPoll,
  liveActive = false,
  pollingFallback,
}: {
  filters: UsageLogFilters
  pollMs: number
  shouldPoll: () => boolean
  liveActive?: boolean
  /** 明确降级为轮询时才开启周期 GET；传入后优先生效，隔离 SSE 建连/重连/握手重试。 */
  pollingFallback?: boolean
}) {
  const pollingAllowed =
    pollingFallback !== undefined ? pollingFallback : !liveActive
  return infiniteQueryOptions({
    queryKey: [...USAGE_LOGS_QUERY_KEY, 'batch', filters] as const,
    queryFn: ({ pageParam, signal }) =>
      fetchUsageLogsPage(filters, pageParam, signal),
    initialPageParam: null as UsageLogCursor | null,
    getNextPageParam: (last) =>
      last.hasMore && last.nextCursor ? last.nextCursor : undefined,
    staleTime: 30_000,
    placeholderData: keepPreviousData,
    refetchOnWindowFocus: false,
    refetchOnReconnect: (query) =>
      pollingAllowed ? true : !query.state.data?.pages.length,
    refetchOnMount: (query) =>
      pollingAllowed ? true : !query.state.data?.pages.length,
    refetchIntervalInBackground: false,
    refetchInterval: (query) => {
      if (
        !pollingAllowed ||
        !shouldPoll() ||
        query.state.fetchStatus !== 'idle'
      ) {
        return false
      }
      const pageCount = query.state.data?.pages.length ?? 0
      return pageCount <= 1 ? pollMs : false
    },
  })
}

/** 筛选统计汇总：与 5s 列表轮询严格解耦，仅在筛选变化或手动刷新时重算。 */
export function usageLogsSummaryQueryOptions(filters: UsageLogFilters) {
  return queryOptions({
    queryKey: [...USAGE_LOGS_QUERY_KEY, 'summary', filters] as const,
    queryFn: () =>
      api<UsageLogsSummary>(
        `/api/panel/usage-logs/summary?${usageLogFiltersQuery(filters)}`
      ),
    placeholderData: keepPreviousData,
    refetchInterval: false,
    refetchOnWindowFocus: false,
  })
}

export function usageLogFilterOptionsQueryOptions(enabled = true) {
  return queryOptions({
    queryKey: [...USAGE_LOGS_QUERY_KEY, 'filter-options'] as const,
    queryFn: () =>
      api<UsageLogFilterOptions>('/api/panel/usage-logs/filter-options'),
    staleTime: 5 * 60_000,
    enabled,
  })
}

export function usageLogSessionSuggestionsQueryOptions(q: string) {
  return queryOptions({
    queryKey: [...USAGE_LOGS_QUERY_KEY, 'session-suggestions', q] as const,
    queryFn: () =>
      api<UsageLogSessionSuggestions>(
        `/api/panel/usage-logs/session-suggestions?q=${encodeURIComponent(q)}&limit=20`
      ),
    enabled: q.length >= 2,
    staleTime: 30_000,
  })
}

export function activeSessionsQueryOptions(
  autoRefreshEnabled = true,
  pollMs = 5000
) {
  return queryOptions({
    queryKey: [...USAGE_LOGS_QUERY_KEY, 'active-sessions'] as const,
    queryFn: () =>
      api<ActiveSessionsData>(
        '/api/panel/usage-logs/active-sessions?minutes=5&limit=50'
      ),
    refetchOnWindowFocus: false,
    refetchIntervalInBackground: false,
    refetchInterval: autoRefreshEnabled
      ? (query) => (query.state.fetchStatus === 'idle' ? pollMs : false)
      : false,
  })
}

export function usageLogsOverviewQueryOptions(
  tz: string,
  refetchInterval: number | false = false
) {
  return queryOptions({
    queryKey: [...USAGE_LOGS_QUERY_KEY, 'overview', tz] as const,
    queryFn: () =>
      api<UsageLogsOverview>(
        `/api/panel/usage-logs/overview?tz=${encodeURIComponent(tz)}`
      ),
    refetchIntervalInBackground: false,
    refetchInterval:
      typeof refetchInterval === 'number'
        ? (query) =>
            query.state.fetchStatus === 'idle' ? refetchInterval : false
        : false,
    refetchOnWindowFocus: false,
  })
}
