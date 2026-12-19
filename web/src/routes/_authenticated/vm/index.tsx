import { createFileRoute } from '@tanstack/react-router'
import { meQueryOptions } from '@/features/auth/queries'
import { VmListPage } from '@/features/vm/list-page'
import { vmsListQueryOptions } from '@/features/vm/queries'

export const Route = createFileRoute('/_authenticated/vm/')({
  loader: ({ context }) => {
    const qc = context.queryClient
    void qc.ensureQueryData(vmsListQueryOptions()).catch(() => undefined)
    const prefetchAdmin = (role?: string) => {
      if (role !== 'admin') return
      void import('@/features/import/gemini-operations')
        .then(({ geminiInventoryOptions }) =>
          qc.ensureQueryData(geminiInventoryOptions())
        )
        .catch(() => undefined)
      void import('@/features/proxies/queries')
        .then(({ proxiesQueryOptions }) =>
          qc.ensureQueryData(proxiesQueryOptions())
        )
        .catch(() => undefined)
    }
    const cachedMe = qc.getQueryData(meQueryOptions().queryKey)
    if (cachedMe) {
      prefetchAdmin(cachedMe.role)
    } else {
      void qc
        .ensureQueryData(meQueryOptions())
        .then((me) => prefetchAdmin(me?.role))
        .catch(() => undefined)
    }
  },
  component: VmListPage,
})
