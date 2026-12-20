import { queryOptions, useQuery } from '@tanstack/react-query'
import { api } from '@/lib/api'
import type { Diagnosis } from '@/features/vm/vm-recovery-types'

export function vmDiagnoseQueryOptions(id: string, enabled = true) {
  return queryOptions({
    queryKey: ['panel', 'vm', id, 'diagnose'] as const,
    queryFn: () =>
      api<Diagnosis>(`/api/panel/vms/${encodeURIComponent(id)}/diagnose`),
    enabled: enabled && !!id,
  })
}

/** 重查进行中或失败时，React Query 仍会提供上次成功的数据。 */
export function useVmDiagnosis(id: string, enabled = true) {
  const query = useQuery(vmDiagnoseQueryOptions(id, enabled))
  const checking = enabled && (query.isFetching || query.isPending)
  const diagnosis =
    enabled && !checking && query.isSuccess ? query.data : undefined
  return {
    checking,
    diagnosis,
    checkedAt: diagnosis?.checked_at || '时间未提供',
    error: enabled && !checking ? query.error : null,
    refetch: query.refetch,
  }
}
