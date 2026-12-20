import { useCallback, useState } from 'react'
import { useBlocker } from '@tanstack/react-router'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import type { GeminiOAuthImportPayload } from '@/features/import/gemini-account-import'
import type { GeminiEnvironment } from '@/features/import/gemini-environments'
import {
  type BeginGeminiWrite,
  geminiResource,
} from '@/features/import/gemini-operations'

export function reauthorizeGeminiWithRt(
  id: string,
  oauthAccount: GeminiOAuthImportPayload
) {
  return api<GeminiEnvironment>(`${geminiResource(id)}/authorization`, {
    method: 'PUT',
    body: JSON.stringify({
      mode: 'refresh_token',
      oauth_account: oauthAccount,
    }),
  })
}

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
        } else if (result === 'changed') {
          toast.info(`${label}时计划已变更，已同步最新状态。`)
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
