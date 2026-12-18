import { createFileRoute } from '@tanstack/react-router'
import { canOpenPath } from '@/config/nav'
import { hasSession } from '@/lib/session'
import { meQueryOptions } from '@/features/auth/queries'
import { OverviewPage } from '@/features/overview'
import { dashboardQueryOptions } from '@/features/overview/queries'

export const Route = createFileRoute('/_authenticated/overview')({
  loader: ({ context }) => {
    if (!hasSession()) return
    const cachedMe = context.queryClient.getQueryData(meQueryOptions().queryKey)
    if (cachedMe) {
      if (canOpenPath(cachedMe.views, '/overview')) {
        void context.queryClient.prefetchQuery(dashboardQueryOptions())
      }
      return
    }
    // `_authenticated` 的 `beforeLoad` 已走 `guardPanelRoute`；仅兜底直接调用 loader 的场景。
    return context.queryClient
      .ensureQueryData(meQueryOptions())
      .then((me) => {
        if (canOpenPath(me.views, '/overview')) {
          void context.queryClient.prefetchQuery(dashboardQueryOptions())
        }
      })
      .catch(() => undefined)
  },
  component: OverviewPage,
})
