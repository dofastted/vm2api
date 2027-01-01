import { queryOptions, useQueryClient } from '@tanstack/react-query'
import type { ProxyPoolPayload } from '@/types/panel-proxy'
import { api } from '@/lib/api'
import { dashboardQueryOptions } from '@/features/overview/queries'
import { vmsListQueryOptions } from '@/features/vm/queries'

export const PROXIES_QUERY_KEY = ['panel', 'proxies'] as const

export function proxiesQueryOptions() {
  return queryOptions({
    queryKey: PROXIES_QUERY_KEY,
    queryFn: ({ signal }) =>
      api<ProxyPoolPayload>('/api/panel/proxies', { signal }),
  })
}

export function useRefreshProxies() {
  const qc = useQueryClient()
  return () =>
    Promise.all([
      qc.invalidateQueries({ queryKey: proxiesQueryOptions().queryKey }),
      qc.invalidateQueries({ queryKey: dashboardQueryOptions().queryKey }),
      qc.invalidateQueries({ queryKey: ['panel', 'vm'] }),
      qc.invalidateQueries({ queryKey: vmsListQueryOptions().queryKey }),
    ])
}
