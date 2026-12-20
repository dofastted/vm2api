import { createFileRoute } from '@tanstack/react-router'
import { meQueryOptions } from '@/features/auth/queries'
import { isViewerRole } from '@/features/auth/read-only'
import { VmListPage } from '@/features/vm/list-page'
import { vmsListQueryOptions } from '@/features/vm/queries'

export const Route = createFileRoute('/_authenticated/vm/')({
  loader: ({ context }) => {
    const qc = context.queryClient
    void qc.ensureQueryData(vmsListQueryOptions()).catch(() => undefined)
    const prefetchAdmin = (role?: string) => {
      // 只读客户的槽位来自 Gemini 库存，和管理员一样提前拉，避免先闪空态。
      if (role !== 'admin' && !isViewerRole(role)) return
      void import('@/features/import/gemini-operations')
        .then(({ geminiInventoryOptions }) =>
          qc.ensureQueryData(geminiInventoryOptions())
        )
        .catch(() => undefined)
      if (role !== 'admin') return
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
