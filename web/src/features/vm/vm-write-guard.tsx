import type { ReactNode } from 'react'
import { useMutationState } from '@tanstack/react-query'
import { useBlocker } from '@tanstack/react-router'
import { toast } from 'sonner'
import { VmWritesContext } from './vm-confirm-dialog'

/** 订阅 mutation 缓存，槽位在轮询中暂时消失也不能提前解除离页保护。 */
export function VmWriteGuard({ children }: { children: ReactNode }) {
  const pending = useMutationState({
    filters: { status: 'pending', predicate: (m) => Boolean(m.meta?.vmWrite) },
    select: (m) =>
      typeof m.meta?.vmWrite === 'function'
        ? String(m.meta.vmWrite(m.state.variables))
        : m.meta?.vmWrite === true
          ? null
          : String(m.meta?.vmWrite),
  })
  return (
    <VmWritesContext.Provider value={pending.filter((id) => id !== null)}>
      {pending.length > 0 && <BlockNavigation />}
      {children}
    </VmWritesContext.Provider>
  )
}
function BlockNavigation() {
  useBlocker({
    shouldBlockFn: ({ current, next }) => {
      if (current.pathname === next.pathname) return false
      toast.info('有操作正在进行。')
      return true
    },
  })
  return null
}
