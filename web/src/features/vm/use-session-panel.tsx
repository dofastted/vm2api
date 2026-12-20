import { useCallback, useState, type ReactNode } from 'react'
import { createPortal } from 'react-dom'

/** 仅保活当前槽位的面板。Radix 关闭时仍可卸载遮罩、焦点锁和滚动锁。 */
export function useSessionPanel(children: ReactNode) {
  const [container, setContainer] = useState<HTMLDivElement | null>(null)
  const attach = useCallback(
    (host: HTMLDivElement | null) => {
      if (!host) return
      const panel = container ?? document.createElement('div')
      host.appendChild(panel)
      if (!container) setContainer(panel)
    },
    [container]
  )
  return {
    outlet: <div ref={attach} />,
    panel: container && createPortal(children, container),
  }
}
