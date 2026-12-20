import { queryOptions } from '@tanstack/react-query'
import type { Dashboard } from '@/types/panel-overview'
import { api } from '@/lib/api'

export function dashboardQueryOptions(refetchInterval?: number) {
  return queryOptions({
    queryKey: ['panel', 'dashboard'] as const,
    queryFn: ({ signal }) => api<Dashboard>('/api/panel/dashboard', { signal }),
    ...(refetchInterval
      ? { refetchInterval, refetchOnWindowFocus: false }
      : {}),
  })
}
