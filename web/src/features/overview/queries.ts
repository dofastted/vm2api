import { queryOptions } from '@tanstack/react-query'
import type { Dashboard } from '@/types/panel-overview'
import { api } from '@/lib/api'

export function dashboardQueryOptions() {
  return queryOptions({
    queryKey: ['panel', 'dashboard'] as const,
    queryFn: () => api<Dashboard>('/api/panel/dashboard'),
  })
}
