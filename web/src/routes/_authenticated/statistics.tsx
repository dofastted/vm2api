import { createFileRoute } from '@tanstack/react-router'
import { canOpenPath } from '@/config/nav'
import { hasSession } from '@/lib/session'
import { meQueryOptions } from '@/features/auth/queries'
import { StatisticsPage } from '@/features/statistics'

export const Route = createFileRoute('/_authenticated/statistics')({
  loader: async ({ context }) => {
    if (!hasSession()) return
    const qc = context.queryClient
    const [queriesMod, formatMod, chartLoaderMod] = await Promise.all([
      import('@/features/statistics/queries'),
      import('@/features/statistics/stats-format'),
      import('@/features/statistics/statistics-area-chart-loader'),
    ])
    const {
      LEADERBOARD_DEFAULT_LIMIT,
      activeSessionsQueryOptions,
      leaderboardQueryOptions,
      statisticsQueryOptions,
      usageOverviewQueryOptions,
    } = queriesMod
    const tz = formatMod.browserTimeZone()
    void chartLoaderMod.preloadStatisticsAreaChart()
    const prefetchRoleQueries = (me?: {
      role?: string
      views?: readonly string[] | null
    }) => {
      if (!canOpenPath(me?.views, '/statistics')) return
      const isUser = me?.role === 'user'
      const firstDim = isUser ? 'vm' : 'user'
      const firstLimit = isUser ? 100 : LEADERBOARD_DEFAULT_LIMIT
      void qc
        .ensureQueryData(usageOverviewQueryOptions(tz))
        .catch(() => undefined)
      void qc
        .ensureQueryData(statisticsQueryOptions('today', firstDim, tz))
        .catch(() => undefined)
      void qc
        .ensureQueryData(
          leaderboardQueryOptions('today', firstDim, firstLimit, tz)
        )
        .catch(() => undefined)
      void qc
        .ensureQueryData(activeSessionsQueryOptions())
        .catch(() => undefined)
    }
    const cachedMe = qc.getQueryData(meQueryOptions().queryKey)
    if (cachedMe) {
      prefetchRoleQueries(cachedMe)
      return
    }
    // 角色无关的总览与活跃会话先并发起飞，同时拉 me 补齐角色维度查询。
    void qc
      .ensureQueryData(usageOverviewQueryOptions(tz))
      .catch(() => undefined)
    void qc.ensureQueryData(activeSessionsQueryOptions()).catch(() => undefined)
    await qc
      .ensureQueryData(meQueryOptions())
      .then((me) => prefetchRoleQueries(me))
      .catch(() => undefined)
  },
  component: StatisticsPage,
})
