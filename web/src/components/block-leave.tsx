import { useBlocker } from '@tanstack/react-router'
import { toast } from 'sonner'

export function BlockLeave() {
  useBlocker({
    enableBeforeUnload: true,
    shouldBlockFn: ({ current, next }) => {
      if (
        current.pathname === next.pathname &&
        JSON.stringify(current.search) === JSON.stringify(next.search)
      )
        return false
      toast.info('有操作正在进行，请等待结果后再离开。')
      return true
    },
  })
  return null
}
