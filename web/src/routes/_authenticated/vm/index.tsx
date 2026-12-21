import { createFileRoute } from '@tanstack/react-router'
import { meQueryOptions } from '@/features/auth/queries'
import { VmListPage } from '@/features/vm/list-page'
import { vmsListQueryOptions } from '@/features/vm/queries'
import { parsePlatform, type VmPlatform } from '@/features/vm/vm-platform'

function VmListRoute() {
  const { platform } = Route.useSearch()
  const navigate = Route.useNavigate()
  return (
    <VmListPage
      openPlatform={platform}
      onOpenPlatform={(next) =>
        void navigate({
          search: { platform: next },
          // 打开记一条历史，后退即关闭；关闭时替换掉它，不留重复的一步。
          replace: !next,
          resetScroll: false,
        })
      }
    />
  )
}

export const Route = createFileRoute('/_authenticated/vm/')({
  validateSearch: (
    search: Record<string, unknown>
  ): { platform?: VmPlatform } => ({
    platform: parsePlatform(search.platform),
  }),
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
  component: VmListRoute,
})
