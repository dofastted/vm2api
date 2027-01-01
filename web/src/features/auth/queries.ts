import { queryOptions } from '@tanstack/react-query'
import { normalizeMeViews } from '@/config/nav'
import type { MeResponse } from '@/types/panel-auth'
import { api } from '@/lib/api'

export function normalizeMe(me: MeResponse): MeResponse {
  const views = normalizeMeViews(me.role, me.views)
  return views === undefined ? me : { ...me, views }
}

export function meQueryOptions(enabled = true) {
  return queryOptions({
    queryKey: ['panel', 'me'] as const,
    queryFn: async ({ signal }) =>
      normalizeMe(await api<MeResponse>('/api/panel/me', { signal })),
    staleTime: 5 * 60_000,
    enabled,
    retry: false,
  })
}
