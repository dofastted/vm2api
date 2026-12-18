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
  options?: {
    isDisabled?: (item: T, index: number) => boolean
    vertical?: boolean
  }
) {
  const len = items.length
  if (!len) return
  const v = options?.vertical ?? true
  const k = event.key
  const step =
    k === 'ArrowRight' || (v && k === 'ArrowDown') || k === 'Home'
      ? 1
      : k === 'ArrowLeft' || (v && k === 'ArrowUp') || k === 'End'
        ? -1
        : 0
  if (!step) return
  event.preventDefault()

  const start =
    k === 'Home'
      ? 0
      : k === 'End'
        ? len - 1
        : (currentIndex >= 0 ? currentIndex : 0) + step
  for (let i = 0; i < len; i++) {
    const idx = (((start + step * i) % len) + len) % len
    if (!options?.isDisabled?.(items[idx], idx)) {
      const group = event.currentTarget.closest(
        '[role="radiogroup"], [role="tablist"]'
      )
      group
        ?.querySelectorAll<HTMLElement>('[role="radio"], [role="tab"]')
        ?.[idx]?.focus()
      onSelect(items[idx])
      return
    }
  }
}
