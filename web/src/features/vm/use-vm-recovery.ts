import { queryOptions } from '@tanstack/react-query'
import { ApiError, api } from '@/lib/api'
import {
  hasDiagnosisChecks,
  type Diagnosis,
} from '@/features/vm/vm-recovery-types'

export function vmDiagnoseQueryOptions(id: string, enabled = true) {
  return queryOptions({
    queryKey: ['panel', 'vm', id, 'diagnose'] as const,
    queryFn: () =>
      api<Diagnosis>(`/api/panel/vms/${encodeURIComponent(id)}/diagnose`),
    select: (diagnosis) => {
      if (!hasDiagnosisChecks(diagnosis)) {
        throw new ApiError(
          '诊断结果不完整，请重新检查',
          200,
          'invalid_diagnosis'
        )
      }
      return diagnosis
    },
    enabled: enabled && !!id,
  })
}
