import {
  createContext,
  useContext,
  useLayoutEffect,
  type ReactNode,
} from 'react'
import { createPortal } from 'react-dom'

export const VmDialogContext = createContext<{
  actions: HTMLDivElement | null
  setPending: (pending: boolean) => void
} | null>(null)

/** 同一授权面板在导入页内联操作，在弹窗中把操作放进固定页脚。 */
export function VmDialogActions({
  children,
  pending = false,
}: {
  children: ReactNode
  pending?: boolean
}) {
  const dialog = useContext(VmDialogContext)
  const setPending = dialog?.setPending
  useLayoutEffect(() => {
    setPending?.(pending)
    return () => setPending?.(false)
  }, [pending, setPending])
  if (!dialog) return children
  return dialog.actions && createPortal(children, dialog.actions)
}

/** 内联按钮只在本面板写入时接管所属弹窗，空闲面板不能撤掉其他操作的锁。 */
export function VmDialogPending({ pending }: { pending: boolean }) {
  return pending ? <VmDialogActions pending>{null}</VmDialogActions> : null
}
