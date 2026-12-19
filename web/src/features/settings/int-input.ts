import type { KeyboardEvent } from 'react'

/** 输入框文本 → 整数并限到 [min, max]；空或非数字回落到 fallback。 */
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

/** 输入过程中的值：只要是数字就原样交出去，不限范围，失焦时再用 settleInt 收口。 */
export function typingInt(raw: string): number | null {
  if (!raw.trim()) return null
  const n = Math.round(Number(raw))
  return Number.isFinite(n) ? n : null
}

export const stepperCommitters = new Set<() => void>()

/** 显式保存（含 Ctrl/Cmd+S）前，统一解析并夹紧所有仍处于输入态的步进框。 */
export function flushStepperCommits() {
  for (const commit of stepperCommitters) commit()
}

/** WAI-ARIA roving-tabindex arrow-key handler for `role="radiogroup"` and `role="tablist"`. */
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
