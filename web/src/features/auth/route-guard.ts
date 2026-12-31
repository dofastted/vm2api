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
  const views = normalizeMeViews(me.role, me.views)
  if (canOpenPath(views, location.pathname)) return me
  if (!preload && !CONSOLE_ENTRIES.includes(canonicalPath(location.pathname))) {
    toast.error('无权访问该页面', { id: 'panel-route-forbidden' })
  }
  throw redirect({ to: homePathFor(views), replace: true })
}
