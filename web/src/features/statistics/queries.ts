import { keepPreviousData, queryOptions } from '@tanstack/react-query'
import type {
  LeaderboardData,
  LeaderboardScope,
  StatisticsData,
  StatsDimension,
  StatsRange,
} from '@/types/panel-statistics'
import type {
  ActiveSessionsData,
  UsageLogsOverview,
} from '@/types/panel-usage-logs'
import { api } from '@/lib/api'

const STATS_KEY = ['panel', 'statistics'] as const

export const LEADERBOARD_DEFAULT_LIMIT = 50

export function usageOverviewQueryOptions(tz: string) {
  return queryOptions({
    queryKey: [...STATS_KEY, 'overview', tz] as const,
    queryFn: ({ signal }) =>
      api<UsageLogsOverview>(
        `/api/panel/usage-logs/overview?tz=${encodeURIComponent(tz)}`,
        { signal }
      ),
    staleTime: 10_000,
    refetchIntervalInBackground: false,
    refetchInterval: (query) =>
      query.state.fetchStatus === 'idle' ? 15_000 : false,
    refetchOnWindowFocus: false,
  })
}

export function statisticsQueryOptions(
  range: StatsRange,
  dimension: StatsDimension,
  tz: string
) {
  return queryOptions({
    queryKey: [...STATS_KEY, 'chart', range, dimension, tz] as const,
    queryFn: ({ signal }) => {
      const qs = new URLSearchParams({ range, dimension, tz })
      return api<StatisticsData>(`/api/panel/statistics?${qs}`, { signal })
    },
    staleTime: 30_000,
    placeholderData: keepPreviousData,
    refetchInterval: range === 'today' ? 15_000 : false,
    refetchIntervalInBackground: false,
    refetchOnWindowFocus: false,
  })
}

export function leaderboardQueryOptions(
  range: StatsRange,
  scope: LeaderboardScope,
  limit: number,
  tz: string
) {
  return queryOptions({
    queryKey: [...STATS_KEY, 'leaderboard', range, scope, limit, tz] as const,
    queryFn: ({ signal }) => {
      const qs = new URLSearchParams({
        range,
        scope,
        limit: String(limit),
        tz,
      })
      return api<LeaderboardData>(`/api/panel/statistics/leaderboard?${qs}`, {
        signal,
      })
    },
    staleTime: 60_000,
    placeholderData: keepPreviousData,
    refetchOnWindowFocus: false,
  })
}

const LIVE_SESSIONS_SHOWN = 12

export function activeSessionsQueryOptions() {
  return queryOptions({
    queryKey: [...STATS_KEY, 'active-sessions'] as const,
    queryFn: ({ signal }) =>
      api<ActiveSessionsData>(
        '/api/panel/usage-logs/active-sessions?minutes=5&limit=50',
        { signal }
      ),
    refetchOnWindowFocus: false,
    refetchIntervalInBackground: false,
    refetchInterval: (query) =>
      query.state.fetchStatus === 'idle' ? 5000 : false,
    select: (data: ActiveSessionsData): ActiveSessionsData =>
      data.sessions.length > LIVE_SESSIONS_SHOWN
        ? { ...data, sessions: data.sessions.slice(0, LIVE_SESSIONS_SHOWN) }
        : data,
  })
}
