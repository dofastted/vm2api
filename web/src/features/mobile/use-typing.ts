import { useEffect, useState } from 'react'

/** 会弹出输入法的控件。 */
const EDITABLE =
  'textarea, [contenteditable="true"], input:not([type="checkbox"], [type="radio"], [type="range"], [type="button"], [type="submit"], [type="reset"], [type="file"], [type="color"])'

/** 输入法至少有这么高；比它小的变化是地址栏在收放。 */
const KEYBOARD_MIN = 120

/**
 * 触屏上是否正在用输入法打字。各家浏览器弹出输入法时缩不缩页面并不一致，所以先看
 * 焦点；输入框还有焦点、输入法却被收起来时，靠可视高度变回去判断。
 */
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
