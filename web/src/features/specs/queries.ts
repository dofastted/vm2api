import { queryOptions, type QueryClient } from '@tanstack/react-query'
import type { CustomSpec, SharedDatabase } from '@/types/panel-computer-specs'
import { api } from '@/lib/api'
import { vmCreateOptionsQueryOptions } from '@/features/vm/queries'

/** 全员共享的自定义规格列表。 */
export function customSpecsQueryOptions() {
  return queryOptions({
    queryKey: ['panel', 'computer-specs'] as const,
    queryFn: async () =>
      (await api<{ items: CustomSpec[] }>('/api/panel/computer-specs')).items ||
      [],
    staleTime: 30_000,
  })
}

/** 系统唯一的共享真机数据库（统计与条目摘要，不含模板内容）。 */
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
