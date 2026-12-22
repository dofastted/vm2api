import { createFileRoute, getRouteApi } from '@tanstack/react-router'
import { meQueryOptions } from '@/features/auth/queries'
import { isViewerRole } from '@/features/auth/read-only'
import { proxiesQueryOptions } from '@/features/proxies/queries'
import { VmListPage } from '@/features/vm/list-page'
import { vmsListQueryOptions } from '@/features/vm/queries'
import { parsePlatform, type VmPlatform } from '@/features/vm/vm-platform'

// 组件里直接用 Route 会让路由文件单独成块，每个页面都要多下载一次。
const vmRoute = getRouteApi('/_authenticated/vm/')

function VmListRoute() {
  const { platform } = vmRoute.useSearch()
  const navigate = vmRoute.useNavigate()
  return (
    <VmListPage
      platform={platform}
      onPlatformChange={(next, options) =>
        void navigate({
          search: { platform: next },
          // 每次切换记一条历史，后退、前进能逐步还原；只有纠正网址时才替换。
          replace: options?.replace,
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
      // 只读客户的槽位来自 Gemini 库存，和管理员一样提前拉，避免先闪空态。
      if (role !== 'admin' && !isViewerRole(role)) return
      void import('@/features/import/gemini-operations')
        .then(({ geminiInventoryOptions }) =>
          qc.ensureQueryData(geminiInventoryOptions())
        )
        .catch(() => undefined)
      if (role !== 'admin') return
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
