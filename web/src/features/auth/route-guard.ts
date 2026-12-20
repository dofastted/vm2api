import { isCancelledError, type QueryClient } from '@tanstack/react-query'
import { redirect, type ParsedLocation } from '@tanstack/react-router'
import { canonicalPath, canOpenPath, normalizeMeViews } from '@/config/nav'
import type { MeResponse } from '@/types/panel-auth'
import { toast } from 'sonner'
import { ApiError } from '@/lib/api'
import { hasSession } from '@/lib/session'
import { homePathFor } from '@/components/layout/data/sidebar-data'
import { meQueryOptions } from './queries'
import { isViewerRole } from './read-only'

/** `/vm/<id>`（单槽详情），不含 `/vm` 列表本身；大小写、末尾斜杠与路由匹配口径一致。 */
export function isVmDetailPath(pathname: string): boolean {
  return /^\/vm\/[^/]+/.test(canonicalPath(pathname))
}

// Welcome, the sidebar logo and the error pages all link here as the console
// entry, so roles without 总览 are sent to their own home without a warning.
const CONSOLE_ENTRY = '/overview'

function redirectToLogin(location: Pick<ParsedLocation, 'pathname' | 'href'>) {
  return redirect({ to: '/login', search: { redirect: location.href } })
}

async function resolveCurrentMe(
  queryClient: QueryClient,
  location: Pick<ParsedLocation, 'pathname' | 'href'>
): Promise<MeResponse> {
  for (let attempt = 0; ; attempt += 1) {
    try {
      return await queryClient.ensureQueryData(meQueryOptions())
    } catch (error) {
      // panelFetch already cleared the expired session on 401.
      if (error instanceof ApiError && error.status === 401) {
        throw redirectToLogin(location)
      }
      if (isCancelledError(error)) {
        if (!hasSession()) throw redirectToLogin(location)
        if (attempt === 0) {
          queryClient.removeQueries({ queryKey: meQueryOptions().queryKey })
          continue
        }
      }
      throw error
    }
  }
}

/**
 * Runs before every page under `_authenticated`. Pages stay unmounted until
 * `/api/panel/me` resolves (shared cache with the layout, so one request);
 * a page outside the role's `views` redirects to the role's home.
 */
export async function guardPanelRoute({
  queryClient,
  location,
  preload,
}: {
  queryClient: QueryClient
  location: Pick<ParsedLocation, 'pathname' | 'href'>
  preload: boolean
}): Promise<MeResponse> {
  const me = await resolveCurrentMe(queryClient, location)
  // 只读客户没有单槽详情接口（/api/panel/vms/:id、…/health 都会 403），回到列表页。
  if (isViewerRole(me.role) && isVmDetailPath(location.pathname)) {
    throw redirect({ to: '/vm', replace: true })
  }
  // 不依赖缓存里的 me 已经归一过：未知角色缺 views 时这里同样收紧为空表。
  const views = normalizeMeViews(me.role, me.views)
  if (canOpenPath(views, location.pathname)) return me
  if (!preload && canonicalPath(location.pathname) !== CONSOLE_ENTRY) {
    toast.error('无权访问该页面', { id: 'panel-route-forbidden' })
  }
  throw redirect({ to: homePathFor(views), replace: true })
}
