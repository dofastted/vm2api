import { useBlocker } from '@tanstack/react-router'
import { toast } from 'sonner'

/** 只在请求在途时挂载。Gemini 详情由路由统一计数，避免重复拦截。 */
export function PendingVmWrite({ action }: { action: string }) {
  useBlocker({
    enableBeforeUnload: true,
    shouldBlockFn: () => {
      toast.info(`${action}有操作正在进行，请等待结果后再离开。`)
      return true
    },
  })
  return null
}
