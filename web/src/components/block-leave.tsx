import { useBlocker } from '@tanstack/react-router'
import { toast } from 'sonner'

/** 只在写请求在途时挂载：拦住路由跳转、后退和刷新，等结果出来再走。 */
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
