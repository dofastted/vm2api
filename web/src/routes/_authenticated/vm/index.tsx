import { lazy, Suspense } from 'react'
import { createFileRoute, getRouteApi } from '@tanstack/react-router'
import { useIsMobile } from '@/hooks/use-mobile'
import { meQueryOptions } from '@/features/auth/queries'
import { proxiesQueryOptions } from '@/features/proxies/queries'
import { VmListPage } from '@/features/vm/list-page'
import { VmListSkeleton } from '@/features/vm/list-skeleton'
import { vmsListQueryOptions } from '@/features/vm/queries'
import { parsePlatform, type VmPlatform } from '@/features/vm/vm-platform'

// 组件里直接用 Route 会让路由文件单独成块，每个页面都要多下载一次。
const vmRoute = getRouteApi('/_authenticated/vm/')

const MobileVmPage = lazy(() =>
  import('@/features/mobile/vm-page').then((m) => ({
    default: m.MobileVmPage,
  }))
)

function VmListRoute() {
  const { platform } = vmRoute.useSearch()
  const navigate = vmRoute.useNavigate()
  const onPlatformChange = (
    next?: VmPlatform,
    options?: { replace?: boolean }
  ) =>
    void navigate({
      search: { platform: next },
      replace: options?.replace,
      resetScroll: false,
    })
  if (useIsMobile()) {
    return (
      <Suspense
        fallback={
          <div className='p-4'>
            <VmListSkeleton />
          </div>
        }
      >
        <MobileVmPage platform={platform} onPlatformChange={onPlatformChange} />
      </Suspense>
    )
  }
  return <VmListPage platform={platform} onPlatformChange={onPlatformChange} />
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
      void qc.ensureQueryData(proxiesQueryOptions()).catch(() => undefined)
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
