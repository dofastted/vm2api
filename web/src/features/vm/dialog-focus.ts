import type { RefObject } from 'react'

export function restoreDialogFocus(ref?: RefObject<HTMLElement | null>) {
  return (event: Event) => {
    const trigger = ref?.current
    if (!trigger?.isConnected) return
    event.preventDefault()
    // 切换弹窗时，焦点归新弹窗所有。
    if (document.activeElement?.closest('[role="dialog"][data-state="open"]'))
      return
    trigger.focus({ preventScroll: true })
  }
}
