import type { ReactNode } from 'react'
import { createPortal } from 'react-dom'
import { create } from 'zustand'

/** 手机顶栏留给页面放自己操作的位置。顶栏按需加载，可能比页面晚挂上。 */
export const useHeaderSlot = create<{
  element: HTMLElement | null
  setElement: (element: HTMLElement | null) => void
}>((set) => ({
  element: null,
  setElement: (element) => set({ element }),
}))

/** 把页面自己的操作放进手机顶栏。 */
export function HeaderActions({ children }: { children: ReactNode }) {
  const element = useHeaderSlot((s) => s.element)
  return element ? createPortal(children, element) : null
}
