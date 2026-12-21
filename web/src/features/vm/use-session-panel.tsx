import { useCallback, useRef, useState, type ReactNode } from 'react'
import { createPortal } from 'react-dom'

/**
 * 仅保活当前槽位的面板。Radix 关闭时仍可卸载遮罩、焦点锁和滚动锁。
 * className 同时挂到出口和保活容器上，弹性父容器的高度才能一路传到面板里。
 */
export function useSessionPanel(children: ReactNode, className?: string) {
  const [container, setContainer] = useState<HTMLDivElement | null>(null)
  // 保活容器只建一次：严格模式下 ref 回调会连挂两次，每次新建会多出一个空容器
  const panelRef = useRef<HTMLDivElement | null>(null)
  const attach = useCallback(
    (host: HTMLDivElement | null) => {
      if (!host) return
      const panel = (panelRef.current ??= document.createElement('div'))
      if (!container) {
        panel.className = className ?? ''
        setContainer(panel)
      }
      host.appendChild(panel)
    },
    [container, className]
  )
  return {
    outlet: <div ref={attach} className={className} />,
    panel: container && createPortal(children, container),
  }
}
