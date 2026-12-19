import { keepPreviousData, queryOptions } from '@tanstack/react-query'
import type {
  AggregatedRiskLogsResponse,
  AggregatedRiskSource,
  DistillRules,
  DynamicRuleMutationRequest,
  JevInterceptConfig,
  ManualDeviceBlockRequest,
  ManualSessionBlockRequest,
  RefusalGuardConfig,
  RiskDynamicRule,
} from '@/types/panel-routing'
import type {
  UsageLogRow,
  UsageLogsBatchResult,
} from '@/types/panel-usage-logs'
import { api } from '@/lib/api'
import { usageLogFiltersQuery } from '@/features/logs/search'

export type GateRow = {
  by: string
  label: string
  keyword: string
  rule: string
  count: number
}

/** `GET /api/panel/protocol-entry`: today's gate verdicts (Shanghai day). */
export type GateStats = {
  since: string
  /** Every inbound inference request today: the denominator for all shares. */
  total: number
  blocked: number
  passed: number
  /** 今日通过前置关卡后仍被上游拒答的漏放请求数。 */
  upstreamRefusals?: number
  blocks?: GateRow[]
  passes?: GateRow[]
  routes?: {
    kind: 'pool' | 'endpoint' | 'model'
    target: string
    count: number
  }[]
}

const LIVE = {
  refetchInterval: 30_000,
  refetchOnWindowFocus: false,
  meta: { silent: true },
} as const

export function gateStatsQueryOptions() {
  return queryOptions({
    queryKey: ['panel', 'protocol-entry'] as const,
    queryFn: ({ signal }) =>
      api<GateStats>('/api/panel/protocol-entry', { signal }),
    ...LIVE,
  })
}

export type RiskFeed = { rows: UsageLogRow[]; more: boolean }

export function upstream400QueryOptions(since: string | undefined) {
  return queryOptions({
    queryKey: ['panel', 'risk-upstream-400', since] as const,
    queryFn: async ({ signal }) => {
      const params = new URLSearchParams({
        upstream_risk_errors: '1',
        include_muted: '1',
        limit: '100',
      })
      if (since) params.set('start_time', since)
      return api<UsageLogsBatchResult>(`/api/panel/usage-logs?${params}`, {
        signal,
      })
    },
    enabled: !!since,
    ...LIVE,
  })
}

/**
 * Blocked and upstream-refused requests since `since`. Gate blocks log as
 * error class `distill` or `refusal`; the upstream's own refusals share
 * `refusal`, so one feed covers both sides of the audit. Passing `via` filters
 * server-side so repeated banned-device hits cannot drown out JEV / upstream rows.
 */
export function riskFeedQueryOptions(since: string | undefined, via?: string) {
  return queryOptions({
    queryKey: ['panel', 'risk-feed', since, via || 'all'] as const,
    queryFn: async ({ signal }): Promise<RiskFeed> => {
      const pull = (errorClass: string) => {
        const qs = usageLogFiltersQuery({
          errorClass,
          startTime: since,
          via: via || undefined,
        })
        qs.set('limit', '100')
        return api<UsageLogsBatchResult>(`/api/panel/usage-logs?${qs}`, {
          signal,
        })
      }
      if (via === 'distill-detect') {
        const distill = await pull('distill')
        return { rows: distill.logs, more: distill.hasMore }
      }
      if (via) {
        const refusal = await pull('refusal')
        return { rows: refusal.logs, more: refusal.hasMore }
      }
      const [distill, refusal] = await Promise.all([
        pull('distill'),
        pull('refusal'),
      ])
      const rows = [...distill.logs, ...refusal.logs].sort(
        (a, b) =>
          b.createdAt.localeCompare(a.createdAt) || b.id.localeCompare(a.id)
      )
      return { rows, more: distill.hasMore || refusal.hasMore }
    },
    enabled: !!since,
    ...LIVE,
  })
}

export function distillQueryOptions() {
  return queryOptions({
    queryKey: ['panel', 'distill'] as const,
    queryFn: () => api<DistillRules>('/api/panel/distill'),
  })
}

export function refusalGuardsQueryOptions() {
  return queryOptions({
    queryKey: ['panel', 'refusal-guards'] as const,
    queryFn: ({ signal }) =>
      api<RefusalGuardConfig>('/api/panel/refusal-guards', { signal }),
    meta: { silent: true },
  })
}

export function jevInterceptQueryOptions() {
  return queryOptions({
    queryKey: ['panel', 'jev-intercept'] as const,
    queryFn: () => api<JevInterceptConfig>('/api/panel/jev-intercept'),
  })
}

export function aggregatedRiskLogsQueryOptions(params: {
  since?: string
  source?: AggregatedRiskSource
  q?: string
  limit?: number
}) {
  const source = params.source ?? 'all'
  const q = (params.q ?? '').trim()
  const limit = params.limit ?? 150
  return queryOptions({
    queryKey: [
      'panel',
      'risk-aggregated-logs',
      params.since ?? '',
      source,
      q,
      limit,
    ] as const,
    queryFn: ({ signal }) => {
      const qs = new URLSearchParams()
      if (params.since) qs.set('since', params.since)
      if (source) qs.set('source', source)
      if (q) qs.set('q', q)
      qs.set('limit', String(limit))
      return api<AggregatedRiskLogsResponse>(
        `/api/panel/risk/aggregated-logs?${qs}`,
        { signal }
      )
    },
    placeholderData: keepPreviousData,
    ...LIVE,
  })
}

export type DynamicRuleMutationResponse = {
  ok?: boolean
  dynamic_rules_count?: number
  dynamic_rules?: RiskDynamicRule[]
}

export function mutateDynamicRule(payload: DynamicRuleMutationRequest) {
  return api<DynamicRuleMutationResponse>('/api/panel/risk/dynamic-rules', {
    method: 'POST',
    body: JSON.stringify(payload),
  })
}

export function blockRefusalDevice(payload: ManualDeviceBlockRequest) {
  return api<RefusalGuardConfig>('/api/panel/refusal-device-blocks', {
    method: 'POST',
    body: JSON.stringify(payload),
  })
}

export function unblockRefusalDevice(deviceId: string) {
  return api<RefusalGuardConfig>('/api/panel/refusal-device-blocks', {
    method: 'DELETE',
    body: JSON.stringify({ device_id: deviceId }),
  })
}

export function blockRefusalSession(payload: ManualSessionBlockRequest) {
  return api<RefusalGuardConfig>('/api/panel/refusal-session-blocks', {
    method: 'POST',
    body: JSON.stringify(payload),
  })
}

export function unblockRefusalSession(sessionId: string) {
  return api<RefusalGuardConfig>('/api/panel/refusal-session-blocks', {
    method: 'DELETE',
    body: JSON.stringify({ session_id: sessionId }),
  })
}

export async function fetchUsageLogByRequestId(
  requestId: string,
  sessionId?: string | null
): Promise<UsageLogRow> {
  const params = new URLSearchParams({
    request_id: requestId,
    include_muted: '1',
    limit: '1',
  })
  if (sessionId) params.set('session_id', sessionId)
  const result = await api<UsageLogsBatchResult>(
    `/api/panel/usage-logs?${params}`
  )
  if (!result.logs[0]) {
    throw new Error('原始请求日志已过保留期或未保存。')
  }
  return result.logs[0]
}
