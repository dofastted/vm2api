import { lazy, Suspense } from 'react'
import { createFileRoute } from '@tanstack/react-router'
import { canOpenPath } from '@/config/nav'
import { hasSession, sessionEpoch } from '@/lib/session'
import { useIsMobile } from '@/hooks/use-mobile'
import { TableSkeleton } from '@/components/page-skeletons'
import { meQueryOptions } from '@/features/auth/queries'
import { KeysPage } from '@/features/keys'

const MobileKeys = lazy(() =>
  import('@/features/mobile/keys-page').then((m) => ({
    default: m.MobileKeys,
  }))
)

function KeysRoute() {
  return useIsMobile() ? (
    <Suspense fallback={<TableSkeleton rows={8} columns={1} />}>
      <KeysPage view={MobileKeys} />
    </Suspense>
  ) : (
    <KeysPage />
  )
}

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
  component: KeysRoute,
})
