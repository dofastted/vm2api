import { useEffect, useRef, useState } from 'react'
import {
  useMutation,
  type UseMutationOptions,
  type UseMutationResult,
} from '@tanstack/react-query'
import { toast } from 'sonner'
import { receiptId } from './queries'

/** 轮询换对象但值不变时保留确认；值变更后即使再次恢复也要重新确认。 */
export function useBoundConfirm(value: unknown, pending = false) {
  const version = JSON.stringify(value)
  const [target, setTarget] = useState<string | null>(null)
  const changed = target !== null && target !== version
  useEffect(() => {
    if (!changed || pending) return
    setTarget(null)
    toast.warning('对象已变化，请重新确认。')
  }, [changed, pending])
  return [
    target !== null && (!changed || pending),
    (open: boolean) => setTarget(open ? version : null),
  ] as const
}

/** 逐次 mutate 回调在卸载后失效，结果通知必须跟随请求本身。 */
export function useVmWrite<T, V = void, C = unknown>(
  id: string | undefined | ((variables: V) => string),
  action: string | ((variables: V) => string),
  {
    lockKey,
    ...options
  }: UseMutationOptions<T, Error, V, C> & {
    lockKey?: (variables: V) => string
  }
): UseMutationResult<T, Error, V, C> {
  const mounted = useRef(true)
  const locks = useRef(new Set<string>())
  useEffect(() => {
    mounted.current = true
    return () => {
      mounted.current = false
    }
  }, [])
  const mutation = useMutation({
    ...options,
    meta: { ...options.meta, vmWrite: id },
    onSettled: async (data, error, variables, result, context) => {
      try {
        await options.onSettled?.(data, error, variables, result, context)
      } finally {
        locks.current.delete(lockKey?.(variables) ?? '')
        if (id && !mounted.current) {
          const name = typeof action === 'string' ? action : action(variables)
          const fallback = typeof id === 'function' ? id(variables) : id
          const target = receiptId(
            data ?? (error as { data?: unknown })?.data,
            fallback
          )
          const label = `槽位 ${target} · ${name}`
          const outcome = data as {
            warning?: string
            status?: string
            ok?: boolean
            deferred_start?: boolean
          }
          if (error) toast.error(`${label}失败。`)
          else if (
            outcome?.warning ||
            outcome?.status === 'running' ||
            outcome?.ok === false ||
            outcome?.deferred_start
          )
            toast.warning(`${label}请核对状态。`)
          else toast.success(`${label}成功。`)
        }
      }
    },
  })
  // 并发时 observer 只跟随最后一次提交，按键防重须覆盖尚未重新渲染的连点。
  const acquire = (variables: V | undefined) => {
    const key = lockKey?.(variables as V) ?? ''
    if (locks.current.has(key) || (!lockKey && mutation.isPending)) return false
    locks.current.add(key)
    return true
  }
  return {
    ...mutation,
    mutate(...args) {
      if (!acquire(args[0])) return
      mutation.mutate(...args)
    },
    mutateAsync(...args) {
      if (!acquire(args[0])) return Promise.reject(new Error('操作正在进行'))
      return mutation.mutateAsync(...args)
    },
  }
}
