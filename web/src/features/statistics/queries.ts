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
import {
  activeSessionsQueryOptions as logsActiveSessionsQueryOptions,
  usageLogsOverviewQueryOptions,
} from '@/features/logs/queries'

const STATS_KEY = ['panel', 'statistics'] as const

export const LEADERBOARD_DEFAULT_LIMIT = 50

export function usageOverviewQueryOptions(tz: string) {
  return queryOptions({
    ...usageLogsOverviewQueryOptions(tz, 15_000),
    queryFn: ({ signal }) =>
      api<UsageLogsOverview>(
        `/api/panel/usage-logs/overview?tz=${encodeURIComponent(tz)}`,
        { signal }
      ),
    staleTime: 10_000,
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

export function activeSessionsQueryOptions(_minutes = 5, limit = 12) {
  return queryOptions({
    ...logsActiveSessionsQueryOptions(true, 5000),
    queryFn: ({ signal }) =>
      api<ActiveSessionsData>(
        '/api/panel/usage-logs/active-sessions?minutes=5&limit=50',
        { signal }
      ),
    select: (data: ActiveSessionsData): ActiveSessionsData =>
      data.sessions.length > limit
        ? { ...data, sessions: data.sessions.slice(0, limit) }
        : data,
  })
}
