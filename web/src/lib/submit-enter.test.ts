import type { KeyboardEvent } from 'react'
import { describe, expect, it, vi } from 'vitest'
import { consumeSubmitEnter } from './submit-enter'

describe('consumeSubmitEnter', () => {
  it.each([
    { key: 'Enter', isComposing: false, keyCode: 13, submits: true },
    { key: 'Enter', isComposing: true, keyCode: 13, submits: false },
    { key: 'Enter', isComposing: false, keyCode: 229, submits: false },
    { key: 'Escape', isComposing: false, keyCode: 27, submits: false },
  ])(
    'handles $key with isComposing=$isComposing and keyCode=$keyCode',
    ({ key, isComposing, keyCode, submits }) => {
      const preventDefault = vi.fn()
      const event = {
        key,
        keyCode,
        nativeEvent: { isComposing },
        preventDefault,
      } as unknown as KeyboardEvent

      expect(consumeSubmitEnter(event)).toBe(submits)
      expect(preventDefault).toHaveBeenCalledTimes(key === 'Enter' ? 1 : 0)
    }
  )
})
