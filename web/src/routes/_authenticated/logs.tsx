import { createFileRoute } from '@tanstack/react-router'
import { LogsPage } from '@/features/logs'
import { validateLogsSearch } from '@/features/logs/search'

export const Route = createFileRoute('/_authenticated/logs')({
  validateSearch: validateLogsSearch,
  loaderDeps: ({ search }) => search,
  loader: async ({ context, deps, preload }) => {
    const [
      { opsSince },
      { resolveMutedClasses },
      { logStatsQueryOptions, usageLogsBatchQueryOptions },
      { filtersToApi, searchToFilters },
    ] = await Promise.all([
      import('@/lib/ops-window'),
      import('@/lib/log-mute'),
      import('@/features/logs/queries'),
      import('@/features/logs/search'),
    ])
    const statsOpts = logStatsQueryOptions(opsSince('1h'))
    const prefetchBatch = (mutedClasses: string[] | null | undefined) => {
      const apiFilters = filtersToApi(
        searchToFilters(deps),
        resolveMutedClasses(mutedClasses)
      )
      return context.queryClient
        .ensureInfiniteQueryData(
          usageLogsBatchQueryOptions({
            filters: apiFilters,
            pollMs: 5000,
            shouldPoll: () => false,
          })
        )
        .catch(() => {})
    }
    if (preload) {
      // 悬停预取先拿到服务端的 muted_error_classes，确保首屏列表 queryKey 与 LogsPage 一致。
      const stats = await context.queryClient
        .ensureQueryData(statsOpts)
        .catch(() => undefined)
      await prefetchBatch(stats?.muted_error_classes)
      return
    }
    // 直接导航时不阻塞页面挂载，保留页内并行加载与各自错误态。
    void context.queryClient.ensureQueryData(statsOpts).catch(() => {})
    const cachedStats = context.queryClient.getQueryData(statsOpts.queryKey)
    if (cachedStats) {
      void prefetchBatch(cachedStats.muted_error_classes)
    }
  },
  component: LogsPage,
})
