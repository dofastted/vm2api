import { queryOptions } from '@tanstack/react-query'
import {
  getSchedulerPool,
  listSchedulerPools,
  listSchedulerSticky,
  type StickyQueryParams,
} from './api'

export const SCHEDULER_POOLS_KEY = ['panel', 'scheduler-pools'] as const
export const SCHEDULER_STICKY_KEY = ['panel', 'scheduler-sticky'] as const

export function schedulerPoolDetailKey(poolId: string) {
  return [...SCHEDULER_POOLS_KEY, poolId] as const
}

export function schedulerPoolsQueryOptions(refetchInterval?: number | false) {
  return queryOptions({
    queryKey: SCHEDULER_POOLS_KEY,
    queryFn: ({ signal }) => listSchedulerPools(signal),
    ...(refetchInterval
      ? {
          refetchInterval,
          refetchIntervalInBackground: false,
          refetchOnWindowFocus: false,
        }
      : {}),
  })
}

export function schedulerPoolDetailQueryOptions(
  poolId: string,
  refetchInterval?: number | false
) {
  return queryOptions({
    queryKey: schedulerPoolDetailKey(poolId),
    queryFn: ({ signal }) => getSchedulerPool(poolId, signal),
    enabled: Boolean(poolId),
    ...(refetchInterval
      ? {
          refetchInterval,
          refetchIntervalInBackground: false,
          refetchOnWindowFocus: false,
        }
      : {}),
  })
}

export function schedulerStickyQueryOptions(params: StickyQueryParams) {
  return queryOptions({
    queryKey: [...SCHEDULER_STICKY_KEY, params] as const,
    queryFn: ({ signal }) => listSchedulerSticky(params, signal),
  })
}
