import { ApiError, isSessionChangedError } from '@/lib/api'

export type QueryErrorContext = {
  meta?: Record<string, unknown>
  state: { data: unknown }
  getObserversCount: () => number
}

/**
 * Global QueryCache toast policy (P2⑦):
 * - Suppress 401 (handled by session expiry), session-change aborts, and explicit `meta.silent`.
 * - Suppress hover/loader prefetches (`observers === 0`) so background preloads
 *   never pop unexpected toasts.
 * - Suppress background polling / SWR revalidation when cached data already
 *   exists (`state.data !== undefined`); inline stale banners handle it.
 * - Allow foreground initial load errors without `silent` to notify the user.
 */
export function shouldNotifyQueryError(
  error: unknown,
  query: QueryErrorContext
): boolean {
  if (error instanceof ApiError && error.status === 401) return false
  if (isSessionChangedError(error)) return false
  if (query.meta?.silent) return false
  if (query.getObserversCount() === 0) return false
  if (query.state.data !== undefined) return false
  return true
}
