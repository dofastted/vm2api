import { queryOptions } from '@tanstack/react-query'
import { normalizeMeViews } from '@/config/nav'
import type { MeResponse } from '@/types/panel-auth'
import { api } from '@/lib/api'

/**
 * 守卫、侧栏和各页都读这一份 `/me`；视图在这里按角色归一（见 `normalizeMeViews`），
 * 角色不明的账号收不到任何控制台页面。
 */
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
