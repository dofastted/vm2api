import type { RefObject } from 'react'

/** 正文保活和页脚操作都可能经 Portal 挂载，在实际弹窗节点上接住失焦。 */
export function keepFocusOnDisable(
  dialog: HTMLElement,
  close: RefObject<HTMLButtonElement | null>
) {
  function handleFocusOut(event: FocusEvent) {
    const { activeElement, body } = dialog.ownerDocument
    if (
      event.relatedTarget ||
      activeElement !== body ||
      !(event.target instanceof HTMLElement) ||
      !event.target.matches(':disabled') ||
      dialog.dataset.state !== 'open' ||
      dialog.ariaHidden === 'true' ||
      dialog.ariaBusy === 'true'
    )
      return

    // 让 Radix 从可用的按钮继续双向循环；请求结束时保留用户的新焦点。
    close.current?.focus({ preventScroll: true })
  }
  dialog.addEventListener('focusout', handleFocusOut)
  return () => dialog.removeEventListener('focusout', handleFocusOut)
}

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
