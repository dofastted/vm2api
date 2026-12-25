import type { QueryState } from '@tanstack/react-query'

export type ReadState = Pick<
  QueryState,
  'fetchStatus' | 'dataUpdatedAt' | 'errorUpdatedAt'
>

/**
 * 离下次轮询还有多久，从上次读取算起。推送改一次缓存，React Query 就重设一次计时器；
 * 固定间隔会被每秒一次的推送一直往后推。
 */
export function untilNextPoll(
  state: ReadState,
  interval: number
): number | false {
  if (state.fetchStatus !== 'idle') return false
  const last = Math.max(state.dataUpdatedAt, state.errorUpdatedAt)
  const elapsed = Math.max(0, Date.now() - last)
  return Math.max(100, interval - elapsed)
}
