import { createFileRoute } from '@tanstack/react-router'
import { canOpenPath } from '@/config/nav'
import { hasSession, sessionEpoch } from '@/lib/session'
import { BILLING_TIME_ZONE } from '@/lib/usage-format'
import { meQueryOptions } from '@/features/auth/queries'
import { StatisticsPage } from '@/features/statistics'

export const Route = createFileRoute('/_authenticated/statistics')({
  loader: async ({ context }) => {
    if (!hasSession()) return
    const epoch = sessionEpoch()
    const isStale = () => !hasSession() || sessionEpoch() !== epoch
    const qc = context.queryClient
    const [queriesMod, chartLoaderMod] = await Promise.all([
      import('@/features/statistics/queries'),
      import('@/features/statistics/statistics-area-chart-loader'),
    ])
    if (isStale()) return
    const {
      LEADERBOARD_DEFAULT_LIMIT,
      activeSessionsQueryOptions,
      leaderboardQueryOptions,
      statisticsQueryOptions,
      usageOverviewQueryOptions,
    } = queriesMod
    const tz = BILLING_TIME_ZONE
    void chartLoaderMod.warmStatisticsAreaChart()
    const prefetchForRole = (me?: {
      role?: string
      views?: readonly string[] | null
    }) => {
      if (isStale() || !canOpenPath(me?.views, '/statistics')) return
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
      prefetchForRole(cachedMe)
      return
    }
    await qc
      .ensureQueryData(meQueryOptions())
      .then((me) => prefetchForRole(me))
      .catch(() => undefined)
  },
  component: StatisticsPage,
})
