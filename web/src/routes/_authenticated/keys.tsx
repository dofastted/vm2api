import { createFileRoute } from '@tanstack/react-router'
import { canOpenPath } from '@/config/nav'
import { hasSession, sessionEpoch } from '@/lib/session'
import { meQueryOptions } from '@/features/auth/queries'
import { KeysPage } from '@/features/keys'

export const Route = createFileRoute('/_authenticated/keys')({
  loader: ({ context }) => {
    if (!hasSession()) return
    const epoch = sessionEpoch()
    const isStale = () => !hasSession() || sessionEpoch() !== epoch
    const qc = context.queryClient
    const prefetch = async (me?: {
      role?: string
      views?: readonly string[] | null
    }) => {
      if (isStale() || !canOpenPath(me?.views, '/keys')) return
      const { apiKeysQueryOptions } = await import('@/features/keys/queries')
      if (isStale()) return
      void qc.ensureQueryData(apiKeysQueryOptions()).catch(() => undefined)
      if (me?.role === 'admin') {
        const { schedulerPoolsQueryOptions } =
          await import('@/features/pools/queries')
        if (isStale()) return
        void qc
          .ensureQueryData(schedulerPoolsQueryOptions())
          .catch(() => undefined)
      }
    }
    const cachedMe = qc.getQueryData(meQueryOptions().queryKey)
    if (cachedMe) return prefetch(cachedMe)
    return qc
      .ensureQueryData(meQueryOptions())
      .then((me) => prefetch(me))
      .catch(() => undefined)
  },
  component: KeysPage,
})
