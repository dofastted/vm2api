import { createFileRoute } from '@tanstack/react-router'
import { canOpenPath } from '@/config/nav'
import { hasSession, sessionEpoch } from '@/lib/session'
import { meQueryOptions } from '@/features/auth/queries'
import { OverviewPage } from '@/features/overview'
import { dashboardQueryOptions } from '@/features/overview/queries'

export const Route = createFileRoute('/_authenticated/overview')({
  loader: ({ context }) => {
    if (!hasSession()) return
    const epoch = sessionEpoch()
    const isStale = () => !hasSession() || sessionEpoch() !== epoch
    const qc = context.queryClient
    const prefetch = (views?: readonly string[] | null) => {
      if (isStale() || !canOpenPath(views, '/overview')) return
      void qc.ensureQueryData(dashboardQueryOptions()).catch(() => undefined)
    }
    const cachedMe = qc.getQueryData(meQueryOptions().queryKey)
    if (cachedMe) return prefetch(cachedMe.views)
    // `_authenticated` 的 `beforeLoad` 已走 `guardPanelRoute`；仅兜底直接调用 loader 的场景。
    return qc
      .ensureQueryData(meQueryOptions())
      .then((me) => prefetch(me.views))
      .catch(() => undefined)
  },
  component: OverviewPage,
})
