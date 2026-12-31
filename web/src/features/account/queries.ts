import { queryOptions } from '@tanstack/react-query'
import type { TwoFactorStatus } from '@/types/panel-auth'
import { twoFactorStatusRequest } from '@/lib/api'

export const TWO_FACTOR_QUERY_KEY = ['panel', '2fa'] as const

export function twoFactorQueryOptions() {
  return queryOptions({
    queryKey: TWO_FACTOR_QUERY_KEY,
    queryFn: (): Promise<TwoFactorStatus> => twoFactorStatusRequest(),
    staleTime: 0,
  })
}
