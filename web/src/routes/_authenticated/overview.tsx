import { createFileRoute } from '@tanstack/react-router'
import { canOpenPath } from '@/config/nav'
import { hasSession } from '@/lib/session'
import { meQueryOptions } from '@/features/auth/queries'
import { OverviewPage } from '@/features/overview'
import { dashboardQueryOptions } from '@/features/overview/queries'

export const Route = createFileRoute('/_authenticated/overview')({
  loader: async ({ context }) => {
    if (!hasSession()) return
    // `_authenticated` 的 `beforeLoad` 已走 `guardPanelRoute`，这里从缓存兜底复核权限，
    // 确保即便直接调用 loader 或预加载，无 `overview` 视图权限的角色也不会发请求。
    const me = await context.queryClient
      .ensureQueryData(meQueryOptions())
      .catch(() => null)
    if (!me || !canOpenPath(me.views, '/overview')) return
    return context.queryClient
      .ensureQueryData(dashboardQueryOptions())
      .catch(() => undefined)
  },
  component: OverviewPage,
})
