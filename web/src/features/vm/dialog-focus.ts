import type { RefObject } from 'react'

export function restoreDialogFocus(ref?: RefObject<HTMLElement | null>) {
  return (event: Event) => {
    const trigger = ref?.current
    if (!trigger?.isConnected) return
    event.preventDefault()
    // 切换弹窗时，焦点归新弹窗所有。
    const active = document.activeElement?.closest(
      '[role="dialog"][data-state="open"], [role="alertdialog"][data-state="open"]'
    )
    if (active && !active.contains(trigger)) return
    trigger.focus({ preventScroll: true })
  }
}
