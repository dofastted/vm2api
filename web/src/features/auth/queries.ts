import { queryOptions } from '@tanstack/react-query'
import type { MeResponse } from '@/types/panel-auth'
import { api } from '@/lib/api'

export function meQueryOptions(enabled = true) {
  return queryOptions({
    queryKey: ['panel', 'me'] as const,
    queryFn: ({ signal }) => api<MeResponse>('/api/panel/me', { signal }),
    staleTime: 5 * 60_000,
    enabled,
    retry: false,
  })
}
