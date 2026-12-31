import type { VmProxySnap } from '@/types/panel-vm'
import {
  Activity,
  CheckSquare,
  Copy,
  Globe,
  Network,
  Power,
  Trash2,
  X,
} from 'lucide-react'
import { cn } from '@/lib/utils'
import { Button } from '@/components/ui/button'
import { Separator } from '@/components/ui/separator'
import type { GeminiSeats } from '@/features/import/gemini-operations'
import {
  partitionProxyBatchTargets,
  quickSelectProxyIds,
  type ProxyBatchAction,
  type ProxyBatchPermissions,
} from '@/features/proxies/proxy-batch-model'
import { copyableProxies } from './proxy-batch-copy'
import { proxyTakesGemini } from './proxy-gemini-seats'

export function ProxyBatchBar({
  gemini,
  visibleProxies,
  selectedProxies,
  hiddenSelectedCount,
  perms,
  onSelectIds,
  onClear,
  onTrigger,
  onExit,
  onCopy,
  copying = false,
  className,
}: {
  visibleProxies: readonly VmProxySnap[]
  gemini?: GeminiSeats | null
  selectedProxies: readonly VmProxySnap[]
  hiddenSelectedCount: number
  perms: ProxyBatchPermissions
  onSelectIds: (ids: string[], mode: 'replace' | 'toggle-all') => void
  onClear: () => void
  onTrigger: (action: ProxyBatchAction) => void
  onCopy?: () => void
  copying?: boolean
  onExit: () => void
  className?: string
}) {
  const copyCount = copyableProxies(selectedProxies).length
  const visibleIds = visibleProxies.map((p) => p.id || '').filter(Boolean)
  const selectedIdSet = new Set(
    selectedProxies.map((p) => p.id || '').filter(Boolean)
  )
  const visibleSelectedCount = visibleIds.filter((id) =>
    selectedIdSet.has(id)
  ).length
  const allVisibleSelected =
    visibleIds.length > 0 && visibleSelectedCount === visibleIds.length

  const failedIds = quickSelectProxyIds(visibleProxies, 'failed')
  const idleIds = quickSelectProxyIds(visibleProxies, 'idle', gemini)

  const probeCount = partitionProxyBatchTargets('probe', selectedProxies)
    .eligible.length
  const anthropicCount = partitionProxyBatchTargets(
    'anthropic',
    selectedProxies
  ).eligible.length
  const geoCount = partitionProxyBatchTargets('geo', selectedProxies).eligible
    .length
  const enableCount = partitionProxyBatchTargets('enable', selectedProxies)
    .eligible.length
  const disableCount = partitionProxyBatchTargets('disable', selectedProxies)
    .eligible.length
  const deleteCount = partitionProxyBatchTargets('delete', selectedProxies)
    .eligible.length

  return (
    <div
      role='region'
      aria-label='代理批量操作栏'
      className={cn(
        'flex flex-wrap items-center gap-x-2 gap-y-2 border-b bg-primary/[0.04] px-4 py-2',
        className
      )}
    >
      <div className='flex flex-wrap items-center gap-1.5'>
        <span className='inline-flex items-center gap-1.5 text-xs font-semibold tabular-nums'>
          <CheckSquare className='size-3.5 text-primary' aria-hidden='true' />
          已选 {selectedProxies.length} 条
        </span>
        {hiddenSelectedCount > 0 ? (
          <span className='text-[11px] text-muted-foreground tabular-nums'>
            （含 {hiddenSelectedCount} 条不在当前筛选）
          </span>
        ) : null}
        <Separator orientation='vertical' className='mx-1 h-4' />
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
            : `全选当前 (${visibleIds.length})`}
        </Button>
        <Button
          type='button'
          size='sm'
          variant='ghost'
          className='h-7 px-2 text-xs'
          disabled={failedIds.length === 0}
          title='勾选当前列表中探测失败或连续失败下线的代理（不含手动禁用和策略屏蔽）'
          onClick={() => onSelectIds(failedIds, 'replace')}
        >
          勾选失败/失效 ({failedIds.length})
        </Button>
        <Button
          type='button'
          size='sm'
          variant='ghost'
          className='h-7 px-2 text-xs'
          disabled={idleIds.length === 0}
          title='勾选当前列表中没有账号绑定或引用的外部代理'
          onClick={() => onSelectIds(idleIds, 'replace')}
        >
          勾选空闲 ({idleIds.length})
        </Button>
        {gemini === null && visibleProxies.some(proxyTakesGemini) && (
          <span role='status' className='text-xs text-muted-foreground'>
            Gemini 绑定情况未知，勾选空闲时将跳过支持 Gemini 的代理。
          </span>
        )}
        {selectedProxies.length > 0 ? (
          <Button
            type='button'
            size='sm'
            variant='ghost'
            className='h-7 gap-1 px-2 text-xs text-muted-foreground'
            onClick={onClear}
          >
            <X className='size-3.5' aria-hidden='true' />
            清空已选
          </Button>
        ) : null}
      </div>

      <div className='ms-auto flex flex-wrap items-center gap-1.5'>
        {onCopy ? (
          <Button
            type='button'
            size='sm'
            variant='outline'
            className='h-7 gap-1 px-2.5 text-xs'
            disabled={copyCount === 0}
            loading={copying}
            title='复制所选外部代理的完整地址（含账密），每行一条，可直接批量导入；自动跳过本地代理'
            onClick={onCopy}
          >
            <Copy className='size-3.5' aria-hidden='true' />
            {copying
              ? '复制中…'
              : `复制地址${copyCount > 0 ? ` (${copyCount})` : ''}`}
          </Button>
        ) : null}
        {perms.probe ? (
          <Button
            type='button'
            size='sm'
            variant='outline'
            className='h-7 gap-1 px-2.5 text-xs'
            disabled={probeCount === 0}
            title={
              probeCount === 0
                ? selectedProxies.length > 0
                  ? '已选代理均受策略限制，暂不支持测通'
                  : '请先选择要测通的代理'
                : `对 ${probeCount} 条代理执行 TCP / SOCKS 测通`
            }
            onClick={() => onTrigger('probe')}
          >
            <Activity className='size-3.5' aria-hidden='true' />
            测通{probeCount > 0 ? ` (${probeCount})` : ''}
          </Button>
        ) : null}
        {perms.probe ? (
          <Button
            type='button'
            size='sm'
            variant='outline'
            className='h-7 gap-1 px-2.5 text-xs'
            disabled={anthropicCount === 0}
            title={
              anthropicCount === 0
                ? selectedProxies.length > 0
                  ? '已选代理均受策略限制，暂不支持测 Anthropic'
                  : '请先选择要测 Anthropic 的代理'
                : `对 ${anthropicCount} 条代理检测到 api.anthropic.com:443 的 TLS 握手（只读，不影响代理健康状态）`
            }
            onClick={() => onTrigger('anthropic')}
          >
            <Network className='size-3.5' aria-hidden='true' />测 Anthropic
            {anthropicCount > 0 ? ` (${anthropicCount})` : ''}
          </Button>
        ) : null}
        {perms.geo ? (
          <Button
            type='button'
            size='sm'
            variant='outline'
            className='h-7 gap-1 px-2.5 text-xs'
            disabled={geoCount === 0}
            title={
              geoCount === 0
                ? selectedProxies.length > 0
                  ? '已选代理均受策略限制，暂不支持测地理'
                  : '请先选择要检测地理位置的代理'
                : `检测 ${geoCount} 条代理的出口国家、城市与时区`
            }
            onClick={() => onTrigger('geo')}
          >
            <Globe className='size-3.5' aria-hidden='true' />
            测地理{geoCount > 0 ? ` (${geoCount})` : ''}
          </Button>
        ) : null}
        {perms.toggle ? (
          <>
            <Button
              type='button'
              size='sm'
              variant='outline'
              className='h-7 gap-1 px-2.5 text-xs'
              disabled={enableCount === 0}
              title={
                enableCount === 0
                  ? selectedProxies.length > 0
                    ? '已选代理均已处于启用状态'
                    : '请先选择要启用的代理'
                  : `启用 ${enableCount} 条代理`
              }
              onClick={() => onTrigger('enable')}
            >
              <Power className='size-3.5' aria-hidden='true' />
              启用{enableCount > 0 ? ` (${enableCount})` : ''}
            </Button>
            <Button
              type='button'
              size='sm'
              variant='destructive-outline'
              className='h-7 gap-1 px-2.5 text-xs'
              disabled={disableCount === 0}
              title={
                disableCount === 0
                  ? selectedProxies.length > 0
                    ? '已选代理均已处于禁用状态'
                    : '请先选择要禁用的代理'
                  : `禁用 ${disableCount} 条代理`
              }
              onClick={() => onTrigger('disable')}
            >
              <Power className='size-3.5' aria-hidden='true' />
              禁用{disableCount > 0 ? ` (${disableCount})` : ''}
            </Button>
          </>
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
            <Trash2 className='size-3.5' aria-hidden='true' />
            删除代理{deleteCount > 0 ? ` (${deleteCount})` : ''}
          </Button>
        ) : null}
        <Separator orientation='vertical' className='mx-0.5 h-4' />
        <Button
          type='button'
          size='sm'
          variant='ghost'
          className='h-7 gap-1 px-2 text-xs text-muted-foreground'
          onClick={onExit}
        >
          <X className='size-3.5' aria-hidden='true' />
          退出
        </Button>
      </div>
    </div>
  )
}
