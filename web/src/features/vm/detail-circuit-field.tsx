import { useState } from 'react'
import { useMutation, useQueryClient } from '@tanstack/react-query'
import type { Vm } from '@/types/panel-vm'
import { RotateCcw } from 'lucide-react'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { cn } from '@/lib/utils'
import { vmCircuit } from '@/lib/vm-status'
import { useNow } from '@/hooks/use-now'
import { Button } from '@/components/ui/button'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { Field } from '@/features/vm/detail-section-primitives'

/** 详情状态板里的 Claude 单元熔断行：状态、连续失败次数、恢复时间、手动重置。 */
export function CircuitField({
  vm,
  now: pageNow,
  canReset = true,
}: {
  vm: Vm
  now: number
  canReset?: boolean
}) {
  const qc = useQueryClient()
  const [confirmReset, setConfirmReset] = useState(false)
  // 熔断窗口通常只有几十秒，页面 30s 心跳太粗；打开期间单独按秒走。
  const open = vm.circuit?.state === 'open'
  const tick = useNow(open ? 1000 : 60_000)
  const now = open ? tick : pageNow
  const reset = useMutation({
    mutationFn: () =>
      api(`/api/panel/vms/${encodeURIComponent(vm.id)}/circuit/reset`, {
        method: 'POST',
        body: JSON.stringify({}),
      }),
    onSuccess: async () => {
      setConfirmReset(false)
      toast.success('熔断已重置')
      await qc.invalidateQueries({ queryKey: ['panel', 'vms'] })
      await qc.invalidateQueries({ queryKey: ['panel', 'vm', vm.id] })
    },
    onError: (error: Error) => toast.error(error.message),
  })
  if (!vm.circuit) return null
  const c = vmCircuit(vm, now)
  const failures = Number(vm.circuit.failures || 0)
  const threshold = Number(vm.circuit.threshold || 0)
  const tone = !c
    ? failures > 0
      ? 'text-[color:var(--status-caution)]'
      : 'text-muted-foreground'
    : c.state === 'open'
      ? 'text-[color:var(--status-bad)]'
      : 'text-[color:var(--status-caution)]'
  const label = !c ? '关闭' : c.state === 'open' ? '熔断中' : '半开 · 等待探测'
  return (
    <Field label='熔断' compact>
      <div className='flex flex-wrap items-center gap-x-2 gap-y-1'>
        <span className={cn('font-medium', tone)}>{label}</span>
        <span className='text-xs text-muted-foreground tabular-nums'>
          连续 400/403/5xx {failures}/{threshold}
        </span>
        {c?.state === 'open' ? (
          <span className='text-xs text-muted-foreground tabular-nums'>
            {Math.max(1, Math.ceil(c.left / 1000))}s 后放行探测
          </span>
        ) : null}
        {c && canReset ? (
          <Button
            size='sm'
            variant='destructive-outline'
            className='h-6 px-1.5 text-xs'
            loading={reset.isPending}
            onClick={() => setConfirmReset(true)}
          >
            <RotateCcw className='size-3' />
            重置熔断
          </Button>
        ) : null}
      </div>
      <ConfirmDialog
        open={confirmReset}
        onOpenChange={setConfirmReset}
        title='重置熔断'
        desc={`重置 ${vm.id} 熔断并放行，异常会再触发。`}
        confirmText='重置熔断'
        destructive
        isLoading={reset.isPending}
        handleConfirm={() => reset.mutate()}
      />
    </Field>
  )
}
