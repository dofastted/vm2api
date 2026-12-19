import { useCallback, useRef, useSyncExternalStore } from 'react'

type ClockBucket = {
  now: number
  listeners: Set<() => void>
  timer: ReturnType<typeof setInterval> | null
}

const clockBuckets = new Map<number, ClockBucket>()

function subscribeSharedClock(intervalMs: number, listener: () => void) {
  let bucket = clockBuckets.get(intervalMs)
  if (!bucket) {
    bucket = {
      now: Date.now(),
      listeners: new Set(),
      timer: null,
    }
    clockBuckets.set(intervalMs, bucket)
  }
  bucket.listeners.add(listener)
  const current = Date.now()
  if (bucket.timer === null) {
    bucket.now = current
    bucket.timer = setInterval(() => {
      bucket!.now = Date.now()
      for (const fn of bucket!.listeners) fn()
    }, intervalMs)
  } else if (current - bucket.now >= intervalMs / 2) {
    bucket.now = current
  }
  return () => {
    bucket!.listeners.delete(listener)
    if (bucket!.listeners.size === 0) {
      if (bucket!.timer !== null) {
        clearInterval(bucket!.timer)
        bucket!.timer = null
      }
      clockBuckets.delete(intervalMs)
    }
  }
}

/** 仅用于单测断言共享时钟活跃间隔数。 */
export function activeSharedClockCount(): number {
  return clockBuckets.size
}

const NOOP_UNSUBSCRIBE = () => {}

/**
 * 共享心跳时钟，驱动分钟精度的倒计时显示。
 * 相同 `intervalMs` 的所有订阅者共享单个 `setInterval`，无订阅者时自动停表。
 */
export function useNow(intervalMs = 30_000, enabled = true): number {
  const initialNowRef = useRef<number | null>(null)
  const prevEnabledRef = useRef(enabled)
  if (initialNowRef.current === null || (enabled && !prevEnabledRef.current)) {
    initialNowRef.current = Date.now()
  }
  prevEnabledRef.current = enabled
  const subscribe = useCallback(
    (onStoreChange: () => void) =>
      enabled
        ? subscribeSharedClock(intervalMs, onStoreChange)
        : NOOP_UNSUBSCRIBE,
    [intervalMs, enabled]
  )
  const getSnapshot = useCallback(() => {
    if (!enabled) return initialNowRef.current!
    return clockBuckets.get(intervalMs)?.now ?? initialNowRef.current!
  }, [intervalMs, enabled])
  const getServerSnapshot = useCallback(() => initialNowRef.current!, [])
  return useSyncExternalStore(subscribe, getSnapshot, getServerSnapshot)
}
