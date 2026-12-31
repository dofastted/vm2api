import { ApiError } from '@/lib/api'

export type QueryErrorContext = {
  meta?: Record<string, unknown>
  state: { data: unknown }
  getObserversCount: () => number
}

export function shouldNotifyQueryError(
  error: unknown,
  query: QueryErrorContext
): boolean {
  if (error instanceof ApiError && error.status === 401) return false
  if (query.meta?.silent) return false
  if (query.getObserversCount() === 0) return false
  if (query.state.data !== undefined) return false
  return true
}
