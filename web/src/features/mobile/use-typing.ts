import { useEffect, useState } from 'react'

const EDITABLE =
  'textarea, [contenteditable="true"], input:not([type="checkbox"], [type="radio"], [type="range"], [type="button"], [type="submit"], [type="reset"], [type="file"], [type="color"])'

const KEYBOARD_MIN = 120

export function useTyping(): boolean {
  const [typing, setTyping] = useState(false)
  useEffect(() => {
    if (!window.matchMedia('(pointer: coarse)').matches) return
    const viewport = window.visualViewport
    const height = () => viewport?.height ?? window.innerHeight
    let editing = false
    let lowest = 0
    const onFocusIn = (e: FocusEvent) => {
      editing = e.target instanceof Element && e.target.matches(EDITABLE)
      lowest = height()
      setTyping(editing)
    }
    const onFocusOut = () => {
      editing = false
      setTyping(false)
    }
    const onResize = () => {
      if (!editing) return
      lowest = Math.min(lowest, height())
      setTyping(height() - lowest < KEYBOARD_MIN)
    }
    document.addEventListener('focusin', onFocusIn)
    document.addEventListener('focusout', onFocusOut)
    viewport?.addEventListener('resize', onResize)
    return () => {
      document.removeEventListener('focusin', onFocusIn)
      document.removeEventListener('focusout', onFocusOut)
      viewport?.removeEventListener('resize', onResize)
    }
  }, [])
  return typing
}
