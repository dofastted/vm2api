import {
  useIsMutating,
  useQueryClient,
  type Mutation,
} from '@tanstack/react-query'
import { toast } from 'sonner'
import { BlockLeave } from '@/components/block-leave'

const vmWrites = {
  predicate: (m: Mutation<unknown, Error, unknown, unknown>) =>
    Boolean(m.meta?.vmWrite) ||
    m.options.mutationKey?.[1] === 'gemini-operation',
}

export function VmWriteGuard() {
  return useIsMutating(vmWrites) > 0 ? <BlockLeave /> : null
}

export function useWriteBusy() {
  const qc = useQueryClient()
  return (action: string) => {
    if (!qc.isMutating(vmWrites)) return false
    toast.info(`有操作正在进行，请等待结果后再${action}。`)
    return true
  }
}

export function useCloseGuard(onOpenChange: (open: boolean) => void) {
  const busy = useWriteBusy()
  return (open: boolean) => {
    if (open || !busy('关闭')) onOpenChange(open)
  }
}
