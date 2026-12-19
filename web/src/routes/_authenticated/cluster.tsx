import { createFileRoute } from '@tanstack/react-router'
import { canOpenPath } from '@/config/nav'
import { hasSession } from '@/lib/session'
import { meQueryOptions } from '@/features/auth/queries'
import { ClusterPage } from '@/features/cluster'
import { dashboardQueryOptions } from '@/features/overview/queries'

export const Route = createFileRoute('/_authenticated/cluster')({
  loader: ({ context }) => {
    if (!hasSession()) return
    const qc = context.queryClient
    const prefetch = async (me?: {
      role?: string
      user?: string
      views?: readonly string[] | null
    }) => {
      if (!canOpenPath(me?.views, '/cluster')) return
      const creatorAccount = me?.role === 'admin' ? me.user : undefined
      void qc.ensureQueryData(dashboardQueryOptions()).catch(() => undefined)
      const { clusterNodesQueryOptions } =
        await import('@/features/cluster/queries')
      void qc
        .ensureQueryData(clusterNodesQueryOptions(false, creatorAccount))
        .catch(() => undefined)
    }
    const cachedMe = qc.getQueryData(meQueryOptions().queryKey)
    if (cachedMe) return prefetch(cachedMe)
    return qc
      .ensureQueryData(meQueryOptions())
      .then((me) => prefetch(me))
      .catch(() => undefined)
  },
  component: ClusterPage,
})
