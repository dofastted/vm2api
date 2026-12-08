import { useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import type { Vm } from '@/types/panel-vm'
import {
  Ban,
  BarChart3,
  CalendarClock,
  Download,
  Gauge,
  Globe,
  LifeBuoy,
  Link2,
  MoreHorizontal,
  Play,
  RefreshCw,
  RotateCcw,
  SlidersHorizontal,
  Star,
  Tag,
  Trash2,
  Undo2,
  UserRoundPlus,
} from 'lucide-react'
import { toast } from 'sonner'
import { canRefreshCredential, credTypeOf } from '@/lib/cred-type'
import { cn } from '@/lib/utils'
import { Button } from '@/components/ui/button'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu'
import { meQueryOptions } from '@/features/auth/queries'
import {
  GEMINI_INVENTORY_KEY,
  probeGeminiEnvironmentUsage,
  syncGeminiEnvironment,
  unwrapGeminiEnvironment,
} from '@/features/import/gemini-operations'
import { isActiveVmPointer } from '@/features/vm/active-vm'
import { restrictionTitle } from '@/features/vm/clear-restriction'
import { useVmActions } from '@/features/vm/vm-actions-context'
import { canReclaimVm } from '@/features/vm/vm-owner'
import { VmPackageDialog } from '@/features/vm/vm-package-dialog'
import { useVmPerms } from '@/features/vm/vm-perms'

/** 无法刷新时给出原因，与详情页 refreshBlocked 文案一致。 */
export function refreshBlockedReason(vm: Vm): string {
  if (canRefreshCredential(vm)) return ''
  return credTypeOf(vm) === 'apikey'
    ? 'Console API Key 不能刷新'
    : '没有 refresh 令牌，无法刷新'
}

/**
 * 行尾扩展菜单：测试链接 / 查看统计 / 重新授权 / 刷新令牌 / 恢复状态 / 恢复服务，
 * 破坏性操作（重置、删除）收在分隔线之后。
 */
export function VmActionMenu({
  vm,
  className,
}: {
  vm: Vm
  className?: string
}) {
  const qc = useQueryClient()
  const actions = useVmActions()
  const me = useQuery(meQueryOptions())
  const [packOpen, setPackOpen] = useState(false)
  const usageProbe = useMutation({
    mutationFn: (target: Vm) => probeGeminiEnvironmentUsage(target.id),
    onSuccess: async (payload, target) => {
      const updated = unwrapGeminiEnvironment(payload)
      if (updated) {
        await syncGeminiEnvironment(qc, updated)
      } else {
        await qc.invalidateQueries({ queryKey: GEMINI_INVENTORY_KEY })
      }
      toast.success(`已通过 agy /usage 更新额度 ${target.name || target.id}`)
    },
    onError: (error: Error) => toast.error(error.message),
  })
  const blocked = refreshBlockedReason(vm)
  const restricted = restrictionTitle(vm)
  const restrictedHint =
    restricted ||
    vm.restriction_text?.trim() ||
    (vm.restriction_reason === 'kernel_faulted'
      ? '内核故障：自动恢复预算已耗尽'
      : '当前没有冷却或熔断')
  const admin = me.data?.role === 'admin'
  const perms = useVmPerms()
  if (vm.gemini) {
    const env = vm.gemini
    const canUsage =
      env.auth_method === 'oauth' &&
      env.auth_state === 'authorized' &&
      env.proxy_ready !== false
    const canRefresh =
      (env.auth_state === 'authorized' ||
        env.auth_state === 'reauth_required') &&
      env.proxy_ready !== false
    const canModels =
      env.auth_state === 'authorized' && env.proxy_ready !== false
    return (
      <>
        <DropdownMenu>
          <DropdownMenuTrigger asChild>
            <Button
              type='button'
              size='icon'
              variant='ghost'
              className={cn(
                'relative size-7 text-muted-foreground pointer-coarse:size-9',
                className
              )}
              aria-label={`更多操作 ${vm.name || vm.id}`}
              onClick={(e) => e.stopPropagation()}
            >
              <MoreHorizontal className='size-4' />
            </Button>
          </DropdownMenuTrigger>
          <DropdownMenuContent
            align='end'
            className='w-44'
            onClick={(e) => e.stopPropagation()}
          >
            <DropdownMenuItem onSelect={() => actions.openTest(vm)}>
              <Play className='text-[color:var(--status-ok)]' />
              连通性测试
            </DropdownMenuItem>
            <DropdownMenuItem onSelect={() => actions.openStats(vm)}>
              <BarChart3 className='text-[color:var(--tier-pro-solid)]' />
              查看统计
            </DropdownMenuItem>
            <DropdownMenuItem onSelect={() => actions.openDetail(vm)}>
              <SlidersHorizontal />
              管理详情
            </DropdownMenuItem>
            {actions.openProxy ? (
              <DropdownMenuItem onSelect={() => actions.openProxy?.(vm)}>
                <Globe />
                代理配置
              </DropdownMenuItem>
            ) : null}
            <DropdownMenuSeparator />
            {env.auth_method !== 'api_key' ? (
              <DropdownMenuItem onSelect={() => actions.openReauth(vm)}>
                <Link2 />
                重新授权
              </DropdownMenuItem>
            ) : null}
            {admin &&
            env.auth_method !== 'api_key' &&
            actions.downloadGeminiJson ? (
              <DropdownMenuItem
                disabled={actions.downloadingJsonId === vm.id}
                onSelect={() => actions.downloadGeminiJson?.(vm)}
              >
                <Download />
                下载原始 JSON
              </DropdownMenuItem>
            ) : null}
            {admin ? (
              <DropdownMenuItem onSelect={() => setPackOpen(true)}>
                <Download />
                打包 JSON
              </DropdownMenuItem>
            ) : null}
            <DropdownMenuItem
              disabled={!canUsage || usageProbe.isPending}
              onSelect={() => usageProbe.mutate(vm)}
            >
              <Gauge />
              探测额度 (agy /usage)
            </DropdownMenuItem>
            <DropdownMenuItem
              disabled={!canRefresh || actions.refreshingId === vm.id}
              onSelect={() => actions.refreshToken(vm)}
            >
              <RefreshCw />
              刷新数据
            </DropdownMenuItem>
            {actions.pullModels ? (
              <DropdownMenuItem
                disabled={!canModels || actions.pullingModelsId === vm.id}
                onSelect={() => actions.pullModels?.(vm)}
              >
                <Download />
                拉取模型
              </DropdownMenuItem>
            ) : null}
            {admin && actions.openAssignOwner ? (
              <DropdownMenuItem
                disabled={actions.ownerBusyId === vm.id}
                onSelect={() => actions.openAssignOwner?.(vm)}
              >
                <UserRoundPlus />
                分配给租户
              </DropdownMenuItem>
            ) : null}
            {admin && actions.openSupplierTag ? (
              <DropdownMenuItem onSelect={() => actions.openSupplierTag?.(vm)}>
                <Tag />
                标记供应商
              </DropdownMenuItem>
            ) : null}
            {admin && actions.openSubscriptionExpiry ? (
              <DropdownMenuItem
                onSelect={() => actions.openSubscriptionExpiry?.(vm)}
              >
                <CalendarClock />
                设置订阅到期
              </DropdownMenuItem>
            ) : null}
            {admin && actions.reclaimOwner && canReclaimVm(vm) ? (
              <DropdownMenuItem
                disabled={actions.ownerBusyId === vm.id}
                onSelect={() => actions.reclaimOwner?.(vm)}
              >
                <Undo2 />
                收回
              </DropdownMenuItem>
            ) : null}
            <DropdownMenuSeparator />
            <DropdownMenuItem
              disabled={!restricted || actions.recoveringId === vm.id}
              title={restrictedHint}
              onSelect={() => actions.recover(vm)}
            >
              <RotateCcw />
              恢复状态
            </DropdownMenuItem>
            {actions.disableGemini || actions.enableGemini || actions.remove ? (
              <DropdownMenuSeparator />
            ) : null}
            {actions.enableGemini && env.auth_state === 'disabled' ? (
              <DropdownMenuItem
                disabled={actions.enablingId === vm.id}
                onSelect={() => actions.enableGemini?.(vm)}
              >
                <Play className='text-[color:var(--status-ok)]' />
                启用
              </DropdownMenuItem>
            ) : null}
            {actions.disableGemini ? (
              <DropdownMenuItem
                disabled={
                  env.auth_state === 'disabled' || actions.disablingId === vm.id
                }
                onSelect={() => actions.disableGemini?.(vm)}
              >
                <Ban />
                停用
              </DropdownMenuItem>
            ) : null}
            {actions.remove ? (
              <DropdownMenuItem
                variant='destructive'
                onSelect={() => actions.remove?.(vm)}
              >
                <Trash2 />
                删除
              </DropdownMenuItem>
            ) : null}
          </DropdownMenuContent>
        </DropdownMenu>
        {admin ? (
          <VmPackageDialog
            kind='gemini'
            vmId={env.id}
            open={packOpen}
            onOpenChange={setPackOpen}
          />
        ) : null}
      </>
    )
  }
  return (
    <>
      <DropdownMenu>
        <DropdownMenuTrigger asChild>
          <Button
            size='icon'
            variant='ghost'
            className={cn(
              'relative size-7 text-muted-foreground pointer-coarse:size-9',
              className
            )}
            aria-label={`更多操作 ${vm.id}`}
            onClick={(e) => e.stopPropagation()}
          >
            <MoreHorizontal className='size-4' />
          </Button>
        </DropdownMenuTrigger>
        <DropdownMenuContent
          align='end'
          className='w-44'
          onClick={(e) => e.stopPropagation()}
        >
          {perms.test ? (
            <DropdownMenuItem onSelect={() => actions.openTest(vm)}>
              <Play className='text-[color:var(--status-ok)]' />
              连通性测试
            </DropdownMenuItem>
          ) : null}
          <DropdownMenuItem onSelect={() => actions.openStats(vm)}>
            <BarChart3 className='text-[color:var(--tier-pro-solid)]' />
            查看统计
          </DropdownMenuItem>
          {perms.credential ? (
            <>
              <DropdownMenuItem onSelect={() => actions.openReauth(vm)}>
                <Link2 />
                重新授权
              </DropdownMenuItem>
              <DropdownMenuItem
                disabled={Boolean(blocked) || actions.refreshingId === vm.id}
                title={blocked || undefined}
                onSelect={() => actions.refreshToken(vm)}
              >
                <RefreshCw />
                刷新令牌
              </DropdownMenuItem>
            </>
          ) : null}
          {admin ? (
            <DropdownMenuItem onSelect={() => setPackOpen(true)}>
              <Download />
              打包 JSON
            </DropdownMenuItem>
          ) : null}
          {admin && actions.openAssignOwner ? (
            <DropdownMenuItem
              disabled={actions.ownerBusyId === vm.id}
              onSelect={() => actions.openAssignOwner?.(vm)}
            >
              <UserRoundPlus />
              分配给租户
            </DropdownMenuItem>
          ) : null}
          {admin && actions.openSupplierTag ? (
            <DropdownMenuItem onSelect={() => actions.openSupplierTag?.(vm)}>
              <Tag />
              标记供应商
            </DropdownMenuItem>
          ) : null}
          {admin && actions.openSubscriptionExpiry ? (
            <DropdownMenuItem
              onSelect={() => actions.openSubscriptionExpiry?.(vm)}
            >
              <CalendarClock />
              设置订阅到期
            </DropdownMenuItem>
          ) : null}
          {admin && actions.reclaimOwner && canReclaimVm(vm) ? (
            <DropdownMenuItem
              disabled={actions.ownerBusyId === vm.id}
              onSelect={() => actions.reclaimOwner?.(vm)}
            >
              <Undo2 />
              收回
            </DropdownMenuItem>
          ) : null}
          {actions.activate ? (
            <DropdownMenuItem
              disabled={
                actions.activatingId === vm.id ||
                (isActiveVmPointer(vm) && !actions.deactivate)
              }
              title={
                isActiveVmPointer(vm)
                  ? '清空面板默认实例，不影响调度'
                  : '写入 vms/active.json，面板默认接口指向当前实例'
              }
              onSelect={() =>
                isActiveVmPointer(vm)
                  ? actions.deactivate?.(vm)
                  : actions.activate?.(vm)
              }
            >
              <Star />
              {isActiveVmPointer(vm) ? '取消活跃' : '设为活跃'}
            </DropdownMenuItem>
          ) : null}
          <DropdownMenuSeparator />
          <DropdownMenuItem
            disabled={!restricted || actions.recoveringId === vm.id}
            title={restrictedHint}
            onSelect={() => actions.recover(vm)}
          >
            <RotateCcw />
            恢复状态
          </DropdownMenuItem>
          {perms.power ? (
            <DropdownMenuItem onSelect={() => actions.openRecovery(vm)}>
              <LifeBuoy />
              恢复服务
            </DropdownMenuItem>
          ) : null}
          {actions.reset || actions.remove ? <DropdownMenuSeparator /> : null}
          {actions.reset ? (
            <DropdownMenuItem onSelect={() => actions.reset?.(vm)}>
              <RotateCcw />
              重置实例
            </DropdownMenuItem>
          ) : null}
          {actions.remove ? (
            <DropdownMenuItem
              variant='destructive'
              onSelect={() => actions.remove?.(vm)}
            >
              <Trash2 />
              删除
            </DropdownMenuItem>
          ) : null}
        </DropdownMenuContent>
      </DropdownMenu>
      {admin ? (
        <VmPackageDialog
          vmId={vm.id}
          open={packOpen}
          onOpenChange={setPackOpen}
        />
      ) : null}
    </>
  )
}
