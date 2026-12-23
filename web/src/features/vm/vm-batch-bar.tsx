import type { Vm } from '@/types/panel-vm'
import {
  CheckSquare,
  Power,
  PowerOff,
  RefreshCcw,
  RotateCcw,
  Trash2,
  X,
} from 'lucide-react'
import { cn } from '@/lib/utils'
import { Button } from '@/components/ui/button'
import { Separator } from '@/components/ui/separator'
import {
  partitionBatchTargets,
  quickSelectIds,
  type VmBatchAction,
} from '@/features/vm/vm-batch-model'
import { type VmBatchPermissions } from '@/features/vm/vm-batch-selection'

export function VmBatchBar({
  visibleVms,
  pageIds,
  selectedVms,
  hiddenSelectedCount,
  perms,
  onSelectIds,
  onClear,
  onTrigger,
  onExit,
  className,
}: {
  /** 全部筛选结果。 */
  visibleVms: readonly Vm[]
  /** 表格分页时本页的槽位；不分页时不传。 */
  pageIds?: readonly string[]
  selectedVms: readonly Vm[]
  hiddenSelectedCount: number
  perms: VmBatchPermissions
  onSelectIds: (ids: string[], mode: 'replace' | 'toggle-all') => void
  onClear: () => void
  onTrigger: (action: VmBatchAction) => void
  onExit: () => void
  className?: string
}) {
  const visibleIds = visibleVms.map((vm) => vm.id)
  const selectedIdSet = new Set(selectedVms.map((vm) => vm.id))
  const visibleSelectedCount = visibleIds.filter((id) =>
    selectedIdSet.has(id)
  ).length
  const allVisibleSelected =
    visibleIds.length > 0 && visibleSelectedCount === visibleIds.length

  const paged = pageIds != null && pageIds.length < visibleIds.length
  const pageSelectedCount = paged
    ? pageIds.filter((id) => selectedIdSet.has(id)).length
    : visibleSelectedCount
  const otherPagesCount = visibleSelectedCount - pageSelectedCount

  const restrictedIds = quickSelectIds(visibleVms, 'restricted')
  const deadIds = quickSelectIds(visibleVms, 'dead')

  const recoverCount = partitionBatchTargets('recover', selectedVms).eligible
    .length
  const enableCount = partitionBatchTargets('enable', selectedVms).eligible
    .length
  const disableCount = partitionBatchTargets('disable', selectedVms).eligible
    .length
  const resetCount = partitionBatchTargets('reset', selectedVms).eligible.length
  const deleteCount = selectedVms.length

  return (
    <div
      role='region'
      aria-label='批量操作栏'
      className={cn(
        'mb-3 flex flex-wrap items-center gap-x-2 gap-y-2 rounded-lg border border-primary/35 bg-card px-3 py-2 shadow-xs',
        className
      )}
    >
      <div className='flex flex-wrap items-center gap-1.5'>
        <span className='inline-flex items-center gap-1.5 text-xs font-semibold tabular-nums'>
          <CheckSquare className='size-3.5 text-primary' aria-hidden='true' />
          已选 {selectedVms.length} 台
        </span>
        {otherPagesCount > 0 ? (
          <span className='text-[11px] text-muted-foreground tabular-nums'>
            （本页 {pageSelectedCount} 台，其他页 {otherPagesCount} 台）
          </span>
        ) : null}
        {hiddenSelectedCount > 0 ? (
          <span className='text-[11px] text-muted-foreground tabular-nums'>
            （含 {hiddenSelectedCount} 台不在当前筛选）
          </span>
        ) : null}
        <Separator
          orientation='vertical'
          className='mx-1 hidden h-4 sm:block'
        />
        {paged ? (
          <Button
            type='button'
            size='sm'
            variant='ghost'
            className='h-7 px-2 text-xs'
            onClick={() => onSelectIds([...pageIds], 'toggle-all')}
          >
            {pageSelectedCount === pageIds.length
              ? `取消本页 (${pageIds.length})`
              : `全选本页 (${pageIds.length})`}
          </Button>
        ) : null}
        <Button
          type='button'
          size='sm'
          variant='ghost'
          className='h-7 px-2 text-xs'
          disabled={visibleIds.length === 0}
          onClick={() => onSelectIds(visibleIds, 'toggle-all')}
        >
          {allVisibleSelected
            ? `取消全选 (${visibleIds.length})`
            : `${paged ? '全选全部筛选结果' : '全选当前'} (${visibleIds.length})`}
        </Button>
        <Button
          type='button'
          size='sm'
          variant='ghost'
          className='h-7 px-2 text-xs'
          disabled={restrictedIds.length === 0}
          title='勾选当前列表中所有冷却、熔断或降智受限的槽位'
          onClick={() => onSelectIds(restrictedIds, 'replace')}
        >
          勾选受限 ({restrictedIds.length})
        </Button>
        <Button
          type='button'
          size='sm'
          variant='ghost'
          className='h-7 px-2 text-xs'
          disabled={deadIds.length === 0}
          title='勾选当前列表中所有不可调度或无效凭证的槽位'
          onClick={() => onSelectIds(deadIds, 'replace')}
        >
          勾选异常 ({deadIds.length})
        </Button>
        {selectedVms.length > 0 ? (
          <Button
            type='button'
            size='sm'
            variant='ghost'
            className='h-7 px-2 text-xs text-muted-foreground'
            onClick={onClear}
          >
            清空
          </Button>
        ) : null}
      </div>

      <div className='flex flex-wrap items-center gap-1.5 sm:ms-auto'>
        {perms.recover ? (
          <Button
            type='button'
            size='sm'
            variant='destructive-outline'
            className='h-7 gap-1 px-2.5 text-xs'
            disabled={recoverCount === 0}
            title={
              recoverCount === 0
                ? '已选槽位当前没有冷却或熔断'
                : `解除 ${recoverCount} 台槽位的冷却、熔断或降智受限`
            }
            onClick={() => onTrigger('recover')}
          >
            <RotateCcw className='size-3.5' />
            恢复状态{recoverCount > 0 ? ` (${recoverCount})` : ''}
          </Button>
        ) : null}
        {perms.schedule ? (
          <>
            <Button
              type='button'
              size='sm'
              variant='outline'
              className='h-7 gap-1 px-2.5 text-xs'
              disabled={enableCount === 0}
              title={
                enableCount === 0
                  ? '已选槽位均已开启调度或已停用'
                  : `开启 ${enableCount} 台槽位调度`
              }
              onClick={() => onTrigger('enable')}
            >
              <Power className='size-3.5' />
              开启调度{enableCount > 0 ? ` (${enableCount})` : ''}
            </Button>
            <Button
              type='button'
              size='sm'
              variant='outline'
              className='h-7 gap-1 px-2.5 text-xs'
              disabled={disableCount === 0}
              title={
                disableCount === 0
                  ? '已选槽位均已关闭调度或已停用'
                  : `关闭 ${disableCount} 台槽位调度`
              }
              onClick={() => onTrigger('disable')}
            >
              <PowerOff className='size-3.5' />
              关闭调度{disableCount > 0 ? ` (${disableCount})` : ''}
            </Button>
          </>
        ) : null}
        {perms.reset ? (
          <Button
            type='button'
            size='sm'
            variant='destructive-outline'
            className='h-7 gap-1 px-2.5 text-xs'
            disabled={resetCount === 0}
            title={
              resetCount === 0
                ? selectedVms.length > 0
                  ? 'Gemini 宿主环境不支持重置槽位'
                  : '请先选择要重置的槽位'
                : `串行重建 ${resetCount} 台槽位`
            }
            onClick={() => onTrigger('reset')}
          >
            <RefreshCcw className='size-3.5' />
            重置槽位{resetCount > 0 ? ` (${resetCount})` : ''}
          </Button>
        ) : null}
        {perms.delete ? (
          <Button
            type='button'
            size='sm'
            variant='destructive-outline'
            className='h-7 gap-1 px-2.5 text-xs'
            disabled={deleteCount === 0}
            onClick={() => onTrigger('delete')}
          >
            <Trash2 className='size-3.5' />
            删除{deleteCount > 0 ? ` (${deleteCount})` : ''}
          </Button>
        ) : null}
        <Separator
          orientation='vertical'
          className='mx-0.5 hidden h-4 sm:block'
        />
        <Button
          type='button'
          size='sm'
          variant='ghost'
          className='h-7 gap-1 px-2 text-xs text-muted-foreground'
          onClick={onExit}
        >
          <X className='size-3.5' />
          退出
        </Button>
      </div>
    </div>
  )
}
