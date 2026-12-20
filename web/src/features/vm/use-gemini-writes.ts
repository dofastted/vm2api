import { useCallback, useState } from 'react'
import { useBlocker } from '@tanstack/react-router'
import { toast } from 'sonner'
import type { BeginGeminiWrite } from '@/features/import/gemini-operations'

/** 离页锁属于路由，在库存短暂移除环境、面板重挂时仍然有效。 */
export function useGeminiWrites(id: string) {
  const [pending, setPending] = useState(0)
  const begin = useCallback<BeginGeminiWrite>(
    (action) => {
      setPending((count) => count + 1)
      let settled = false
      return (result, detached) => {
        if (settled) return
        settled = true
        setPending((count) => count - 1)
        if (!detached) return
        const label = `Gemini 环境 ${id} · ${action}`
        if (result === 'success') {
          toast.success(
            action === '重建设备标识'
              ? `${label}成功，请重新提交兑换码。`
              : `${label}成功。`
          )
        } else if (result === 'cancelled') {
          toast.info(`${label}已取消。`)
        } else if (result === 'unknown') {
          toast.warning(`${label}结果未确认，请检查环境状态。`)
        } else {
          toast.error(
            action === 'CRAGGemini 兑换'
              ? `${label}未成功，请核对宿主订阅状态后重试。`
              : `${label}失败，请核对状态后重试。`
          )
        }
      }
    },
    [id]
  )
  useBlocker({
    disabled: !pending,
    shouldBlockFn: ({ current, next }) => {
      if (current.pathname === next.pathname) return false
      toast.info(`Gemini 环境 ${id} 有操作正在进行，请等待结果后再离开。`)
      return true
    },
  })
  return { begin, pending: pending > 0 }
}
