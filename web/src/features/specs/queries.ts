import { queryOptions, type QueryClient } from '@tanstack/react-query'
import type { CustomSpec, SharedDatabase } from '@/types/panel-computer-specs'
import { api } from '@/lib/api'
import { vmCreateOptionsQueryOptions } from '@/features/vm/queries'

export function customSpecsQueryOptions() {
  return queryOptions({
    queryKey: ['panel', 'computer-specs'] as const,
    queryFn: async () =>
      (await api<{ items: CustomSpec[] }>('/api/panel/computer-specs')).items ||
      [],
    staleTime: 30_000,
  })
}

export function sharedDatabaseQueryOptions() {
  return queryOptions({
    queryKey: ['panel', 'computer-databases'] as const,
    queryFn: () => api<SharedDatabase>('/api/panel/computer-databases'),
    staleTime: 30_000,
  })
}

export function invalidateSpecData(
  qc: QueryClient,
  queryKey: readonly unknown[]
) {
  return Promise.all([
    qc.invalidateQueries({ queryKey }),
    qc.invalidateQueries({ queryKey: vmCreateOptionsQueryOptions().queryKey }),
  ])
}
