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
    return qc
      .ensureQueryData(meQueryOptions())
      .then((me) => prefetch(me.views))
      .catch(() => undefined)
  },
  component: OverviewPage,
})
