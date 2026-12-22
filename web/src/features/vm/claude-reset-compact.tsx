import { useMutation, useQueryClient } from '@tanstack/react-query'
import { useNavigate } from '@tanstack/react-router'
import type { Vm } from '@/types/panel-vm'
import { RefreshCw, RotateCcw } from 'lucide-react'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { Button } from '@/components/ui/button'
import { dashboardQueryOptions } from '@/features/overview/queries'
import {
  claudeResetCount,
  type ResetPayload,
} from '@/features/vm/claude-reset-cards'
import { vmQueryOptions, vmsListQueryOptions } from '@/features/vm/queries'
import { useVmPerms } from '@/features/vm/vm-perms'

export function useResetMutations(vm: Vm) {
  const qc = useQueryClient()
  const refreshAll = async () => {
    await Promise.all([
      qc.invalidateQueries({ queryKey: vmQueryOptions(vm.id).queryKey }),
      qc.invalidateQueries({ queryKey: vmsListQueryOptions().queryKey }),
      qc.invalidateQueries({ queryKey: dashboardQueryOptions().queryKey }),
    ])
  }
  const queryCredits = useMutation({
    mutationFn: () =>
      api<ResetPayload>(
        `/api/panel/vms/${encodeURIComponent(vm.id)}/claude-reset/query`,
        { method: 'POST' }
      ),
    onSuccess: async (data) => {
      await refreshAll()
      const count = claudeResetCount(data?.claude_reset_credits)
      toast.success(
        data?.claude_reset_credits
          ? `已查询，重置卡 ${count} 张`
          : '已查询限额重置'
      )
    },
    onError: (error: Error) => toast.error(error.message),
  })
  return { queryCredits, refreshAll }
}

/** 列表 / 卡片 / 统计弹窗：只显示总张数，点「限额重置」去详情页选卡。 */
export function CompactResetActions({ vm }: { vm: Vm }) {
  return useVmPerms().credential ? <CompactResetButtons vm={vm} /> : null
}

function CompactResetButtons({ vm }: { vm: Vm }) {
  const navigate = useNavigate()
  const { queryCredits } = useResetMutations(vm)
  const credits = vm.claude_reset_credits
  const count = claudeResetCount(credits)
  return (
    <div
      className='flex flex-wrap items-center gap-1'
      data-row-actions
      onClick={(event) => event.stopPropagation()}
      onKeyDown={(event) => event.stopPropagation()}
    >
      <Button
        size='sm'
        variant='ghost'
        loading={queryCredits.isPending}
        title='查询 Claude 原生限额重置卡（只读，不消耗）'
        className='h-6 gap-1 px-1.5 text-[11px] text-muted-foreground'
        onClick={() => queryCredits.mutate()}
      >
        <RefreshCw className='size-3' aria-hidden='true' />
        {`限额查询${credits ? ` ${count}` : ''}`}
      </Button>
      <Button
        size='sm'
        variant='ghost'
        disabled={queryCredits.isPending || count < 1}
        title={
          count < 1 ? '先查询 Claude 限额重置卡' : '到详情页选择要用的重置卡'
        }
        className='h-6 gap-1 px-1.5 text-[11px] text-muted-foreground disabled:text-muted-foreground/50'
        onClick={() => navigate({ to: '/vm/$id', params: { id: vm.id } })}
      >
        <RotateCcw className='size-3' />
        限额重置
      </Button>
    </div>
  )
}
