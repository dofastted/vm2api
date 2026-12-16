import { useRef, type MouseEvent } from 'react'
import useDialogState from '@/hooks/use-dialog-state'

// 同一个弹窗有多个入口，关闭时将焦点还给实际点击的按钮。
export function useSettingsDialog<Kind extends string>(
  saving: boolean,
  prepareDraft: () => void
) {
  const [dialog, setDialog] = useDialogState<Kind>()
  const trigger = useRef<HTMLButtonElement>(null)

  const openDialog = (kind: Kind) => (event: MouseEvent<HTMLButtonElement>) => {
    if (saving) return
    trigger.current = event.currentTarget
    prepareDraft()
    setDialog(kind)
  }

  return {
    dialog,
    openDialog,
    dialogProps: {
      open: dialog !== null,
      saving,
      onClose: () => setDialog(null),
      onCloseAutoFocus(event: Event) {
        event.preventDefault()
        trigger.current?.focus()
      },
    },
  }
}
