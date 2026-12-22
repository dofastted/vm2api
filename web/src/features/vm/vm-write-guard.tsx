import {
  useIsMutating,
  useQueryClient,
  type Mutation,
} from '@tanstack/react-query'
import { toast } from 'sonner'
import { BlockLeave } from '@/components/block-leave'

/** 槽位的写请求带 `meta.vmWrite`；Gemini 环境弹窗的写请求共用一个 mutationKey。 */
const vmWrites = {
  predicate: (m: Mutation<unknown, Error, unknown, unknown>) =>
    Boolean(m.meta?.vmWrite) ||
    m.options.mutationKey?.[1] === 'gemini-operation',
}

/** 订阅 mutation 缓存，槽位在轮询中暂时消失也不会提前解除拦截。 */
export function VmWriteGuard() {
  return useIsMutating(vmWrites) > 0 ? <BlockLeave /> : null
}

/** 有写请求在途时提示并返回 true。直接查缓存，不等组件重渲染，连点也拦得住。 */
export function useWriteBusy() {
  const qc = useQueryClient()
  return (action: string) => {
    if (!qc.isMutating(vmWrites)) return false
    toast.info(`有操作正在进行，请等待结果后再${action}。`)
    return true
  }
}

/** 写请求在子面板里的弹窗：在途时忽略 Esc、点外部和关闭按钮。 */
export function useCloseGuard(onOpenChange: (open: boolean) => void) {
  const busy = useWriteBusy()
  return (open: boolean) => {
    if (open || !busy('关闭')) onOpenChange(open)
  }
}
