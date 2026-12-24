import { isCancelledError, type QueryClient } from '@tanstack/react-query'
import { redirect, type ParsedLocation } from '@tanstack/react-router'
import {
  canonicalPath,
  canOpenPath,
  consoleEntry,
  normalizeMeViews,
} from '@/config/nav'
import type { MeResponse } from '@/types/panel-auth'
import { toast } from 'sonner'
import { ApiError } from '@/lib/api'
import { hasSession } from '@/lib/session'
import { homePathFor } from '@/components/layout/data/sidebar-data'
import { meQueryOptions } from './queries'

// Welcome, the sidebar logo and the error pages all link to a console entry, so
// roles without 总览 (or 待办 on a phone) go to their own home without a warning.
const CONSOLE_ENTRIES: readonly string[] = [
  consoleEntry(false),
  consoleEntry(true),
]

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
  // 不依赖缓存里的 me 已经归一过：角色不明又缺 views 时这里同样收紧为空表。
  const views = normalizeMeViews(me.role, me.views)
  if (canOpenPath(views, location.pathname)) return me
  if (!preload && !CONSOLE_ENTRIES.includes(canonicalPath(location.pathname))) {
    toast.error('无权访问该页面', { id: 'panel-route-forbidden' })
  }
  throw redirect({ to: homePathFor(views), replace: true })
}
