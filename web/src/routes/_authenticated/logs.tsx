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
    const filters = searchToFilters(deps)
    const prefetchBatch = (mutedClasses: string[] | null | undefined) => {
      const apiFilters = filtersToApi(
        filters,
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
    const statsPromise = context.queryClient.ensureQueryData(statsOpts)
    const cachedStats = context.queryClient.getQueryData(statsOpts.queryKey)
    if (filters.errorClass || cachedStats) {
      void statsPromise.catch(() => {})
      void prefetchBatch(cachedStats?.muted_error_classes)
      return
    }
    if (preload) {
      // 悬停预取在后台等 stats 解析完 muted_error_classes 后再链式预取首屏列表，
      // 不 await 网络请求，避免预取进行中点击链接阻塞路由切换。
      void statsPromise
        .then((stats) => prefetchBatch(stats?.muted_error_classes))
        .catch(() => {})
      return
    }
    void statsPromise.catch(() => {})
  },
  component: LogsPage,
})
