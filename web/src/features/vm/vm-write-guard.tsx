import type { ReactNode } from 'react'
import { useIsMutating } from '@tanstack/react-query'
import { useBlocker } from '@tanstack/react-router'
import { toast } from 'sonner'

/** 订阅 mutation 缓存，槽位在轮询中暂时消失也不能提前解除离页保护。 */
export function VmWriteGuard({ children }: { children: ReactNode }) {
  const pending = useIsMutating({
    predicate: (m) => Boolean(m.meta?.vmWrite),
  })
  return (
    <>
      {pending > 0 && <BlockNavigation />}
      {children}
    </>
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
