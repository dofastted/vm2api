import { queryOptions, useQueryClient } from '@tanstack/react-query'
import type { ProxyPoolPayload } from '@/types/panel-proxy'
import { api } from '@/lib/api'
import { geminiInventoryOptions } from '@/features/import/gemini-operations'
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

export function proxiesGeminiInventoryQueryOptions(enabled: boolean) {
  return {
    ...geminiInventoryOptions(),
    enabled,
    refetchInterval: false as const,
  }
}

/** 代理池写操作后同时刷新池与槽位：绑定关系两边都展示。 */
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
