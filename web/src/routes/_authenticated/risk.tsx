import { createFileRoute } from '@tanstack/react-router'
import { canOpenPath } from '@/config/nav'
import { hasSession, sessionEpoch } from '@/lib/session'
import { meQueryOptions } from '@/features/auth/queries'
import { RiskAuditPage } from '@/features/risk'
import { riskSearch } from '@/features/risk/model'

export const Route = createFileRoute('/_authenticated/risk')({
  validateSearch: riskSearch,
  loader: ({ context }) => {
    if (!hasSession()) return
    const epoch = sessionEpoch()
    const isStale = () => !hasSession() || sessionEpoch() !== epoch
    const qc = context.queryClient
    const prefetch = async (views?: readonly string[] | null) => {
      if (isStale() || !canOpenPath(views, '/risk')) return
      const { gateStatsQueryOptions, refusalGuardsQueryOptions } =
        await import('@/features/risk/queries')
      if (isStale()) return
      void qc.ensureQueryData(gateStatsQueryOptions()).catch(() => undefined)
      void qc
        .ensureQueryData(refusalGuardsQueryOptions())
        .catch(() => undefined)
    }
    const cachedMe = qc.getQueryData(meQueryOptions().queryKey)
    if (cachedMe) return prefetch(cachedMe.views)
    return qc
      .ensureQueryData(meQueryOptions())
      .then((me) => prefetch(me.views))
      .catch(() => undefined)
  },
  component: RiskAuditPage,
})
