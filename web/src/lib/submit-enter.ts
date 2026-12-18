import type { KeyboardEvent } from 'react'

export function consumeSubmitEnter(event: KeyboardEvent): boolean {
  if (event.key !== 'Enter') return false
  event.preventDefault()
  return !event.nativeEvent.isComposing && event.keyCode !== 229
}
