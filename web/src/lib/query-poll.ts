import type { QueryState } from '@tanstack/react-query'

export type ReadState = Pick<
  QueryState,
  'fetchStatus' | 'dataUpdatedAt' | 'errorUpdatedAt'
>

// Measure from last fetch: SSE cache updates reset fixed refetchInterval timers.
export function untilNextPoll(
  state: ReadState,
  interval: number
): number | false {
  if (state.fetchStatus !== 'idle') return false
  const last = Math.max(state.dataUpdatedAt, state.errorUpdatedAt)
  const elapsed = Math.max(0, Date.now() - last)
  return Math.max(100, interval - elapsed)
}
