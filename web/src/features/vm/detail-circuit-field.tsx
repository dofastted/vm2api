import { useRef, useState } from 'react'
import { useMutation, useQueryClient } from '@tanstack/react-query'
import type { Vm } from '@/types/panel-vm'
import { RotateCcw } from 'lucide-react'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { cn } from '@/lib/utils'
import { vmCircuit } from '@/lib/vm-status'
import { useNow } from '@/hooks/use-now'
import { Button } from '@/components/ui/button'
import { Field } from '@/features/vm/detail-section-primitives'
import { VmConfirmDialog } from './vm-confirm-dialog'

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
  const trigger = useRef<HTMLButtonElement>(null)
  const mutationKey = ['panel', 'vm', vm.id, 'reset-circuit'] as const
  // 熔断窗口通常只有几十秒，页面 30s 心跳太粗；打开期间单独按秒走。
  const open = vm.circuit?.state === 'open'
  const tick = useNow(open ? 1000 : 60_000)
  const now = open ? tick : pageNow
  const reset = useMutation({
    mutationKey,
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
  const { failures, threshold, open_until } = vm.circuit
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
          连续 400/403/5xx {failures ?? '未知'}/{threshold ?? '未知'}
        </span>
        {c?.state === 'open' && c.until ? (
          <span className='text-xs text-muted-foreground tabular-nums'>
            {Math.max(1, Math.ceil(c.left / 1000))}s 后放行探测
          </span>
        ) : null}
        {c && canReset ? (
          <Button
            ref={trigger}
            size='sm'
            variant='destructive-outline'
            className='h-6 px-1.5 text-xs'
            onClick={() => {
              reset.reset()
              setConfirmReset(true)
            }}
          >
            <RotateCcw className='size-3' />
            重置熔断
          </Button>
        ) : null}
      </div>
      <VmConfirmDialog
        vm={vm}
        returnFocusRef={trigger}
        error={reset.error}
        disabled={!c || !canReset}
        open={confirmReset}
        onOpenChange={setConfirmReset}
        title='重置熔断'
        desc={
          <>
            <p>
              连续 400/403/5xx {failures ?? '未知'}/{threshold ?? '未知'} ·
              限制至{' '}
              {open_until
                ? new Date(open_until).toLocaleString('zh-CN')
                : '未提供'}
            </p>
            仅重置熔断并放行，异常会再次触发。
          </>
        }
        confirmText='重置熔断'
        destructive
        isLoading={reset.isPending}
        handleConfirm={() => !qc.isMutating({ mutationKey }) && reset.mutate()}
      />
    </Field>
  )
}
