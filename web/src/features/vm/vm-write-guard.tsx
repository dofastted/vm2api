import {
  useIsMutating,
  useQueryClient,
  type Mutation,
} from '@tanstack/react-query'
import { toast } from 'sonner'
import { BlockLeave } from '@/components/block-leave'

/** 弹窗里的写请求带 `meta.vmWrite`；Gemini 环境弹窗的写请求共用一个 mutationKey。 */
const vmWrites = {
  predicate: (m: Mutation<unknown, Error, unknown, unknown>) =>
    Boolean(m.meta?.vmWrite) ||
    m.options.mutationKey?.[1] === 'gemini-operation',
}

/** 订阅 mutation 缓存，槽位在轮询中暂时消失也不会提前解除拦截。 */
export function VmWriteGuard() {
  return useIsMutating(vmWrites) > 0 ? <BlockLeave /> : null
}

/** 写请求在子面板里的弹窗：在途时忽略 Esc、点外部和关闭按钮。 */
export function useCloseGuard(onOpenChange: (open: boolean) => void) {
  const qc = useQueryClient()
  return (open: boolean) => {
    if (open || !qc.isMutating(vmWrites)) onOpenChange(open)
    else toast.info('有操作正在进行，请等待结果后再关闭。')
  }
}
