import type { ReactNode } from 'react'
import { createPortal } from 'react-dom'
import { create } from 'zustand'

export const useHeaderSlot = create<{
  element: HTMLElement | null
  setElement: (element: HTMLElement | null) => void
}>((set) => ({
  element: null,
  setElement: (element) => set({ element }),
}))

export function HeaderActions({ children }: { children: ReactNode }) {
  const element = useHeaderSlot((s) => s.element)
  return element ? createPortal(children, element) : null
}
