export type InputModality = 'keyboard' | 'pointer'

export interface DetailActivationEventLike {
  detail?: number
  pointerType?: string
  nativeEvent?: {
    detail?: number
    pointerType?: string
  }
}

export interface FocusableElement {
  isConnected: boolean
  focus: (options?: FocusOptions) => void
}

const MODIFIER_KEYS = new Set([
  'Shift',
  'Control',
  'Alt',
  'Meta',
  'AltGraph',
  'CapsLock',
  'NumLock',
  'ScrollLock',
])

export function isNonModifierKey(key: string): boolean {
  return !MODIFIER_KEYS.has(key)
}

export function pickConnectedFocusTarget(
  candidates: ReadonlyArray<FocusableElement | null | undefined>
): FocusableElement | null {
  for (const candidate of candidates) {
    if (
      candidate &&
      candidate.isConnected === true &&
      typeof candidate.focus === 'function'
    ) {
      return candidate
    }
  }
  return null
}

export function resolveRestoreFocusOnDetailClose({
  event,
  lastInputModality,
  target,
}: {
  event?: DetailActivationEventLike | null
  lastInputModality: InputModality | null
  target?: Element | null
}): boolean {
  const native = event?.nativeEvent ?? event
  if (
    native?.pointerType === 'mouse' ||
    native?.pointerType === 'touch' ||
    native?.pointerType === 'pen'
  ) {
    return false
  }
  if (typeof native?.detail === 'number' && native.detail > 0) {
    return false
  }
  if (lastInputModality === 'keyboard') return true

  const el =
    target === undefined
      ? typeof document !== 'undefined'
        ? document.activeElement
        : null
      : target

  if (event != null) {
    if (el && typeof el.matches === 'function') {
      try {
        if (el.matches(':focus-visible')) return true
      } catch {
        if (lastInputModality !== 'pointer') return true
      }
    }
  }

  if (lastInputModality === 'pointer') return false

  if (el && typeof el.matches === 'function') {
    try {
      return el.matches(':focus-visible')
    } catch {
      return true
    }
  }
  return true
}
