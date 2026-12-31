import type { KeyboardEvent } from 'react'

export function settleInt(
  raw: string,
  min: number,
  max: number,
  fallback: number
): number {
  if (!raw.trim()) return fallback
  const n = Math.round(Number(raw))
  if (!Number.isFinite(n)) return fallback
  return Math.min(max, Math.max(min, n))
}

export function typingInt(raw: string): number | null {
  if (!raw.trim()) return null
  const n = Math.round(Number(raw))
  return Number.isFinite(n) ? n : null
}

export function handleRovingKeyDown<T>(
  event: KeyboardEvent<HTMLElement>,
  items: readonly T[],
  currentIndex: number,
  onSelect: (item: T) => void,
  vertical = true
) {
  const len = items.length
  const k = event.key
  const step =
    k === 'ArrowRight' || (vertical && k === 'ArrowDown')
      ? 1
      : k === 'ArrowLeft' || (vertical && k === 'ArrowUp')
        ? -1
        : 0
  const idx = step
    ? (currentIndex + step + len) % len
    : k === 'Home'
      ? 0
      : k === 'End'
        ? len - 1
        : -1
  if (idx < 0 || !len) return
  event.preventDefault()
  event.currentTarget
    .closest('[role="radiogroup"],[role="tablist"]')
    ?.querySelectorAll<HTMLElement>('[role="radio"],[role="tab"]')
    ?.[idx]?.focus()
  onSelect(items[idx])
}
