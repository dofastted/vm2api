import { useRef } from 'react'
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
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from '@/components/ui/tooltip'
import { isActiveVmPointer } from '@/features/vm/active-vm'
import { restrictionTitle } from '@/features/vm/clear-restriction'
import {
  isReadOnlyActions,
  useVmActions,
} from '@/features/vm/vm-actions-context'
import { canReclaimVm } from '@/features/vm/vm-owner'
import { useVmPerms } from '@/features/vm/vm-perms'

/** 无法刷新时给出原因，与详情页 refreshBlocked 文案一致。 */
export function refreshBlockedReason(vm: Vm): string {
  if (canRefreshCredential(vm)) return ''
  return credTypeOf(vm) === 'apikey'
    ? 'Console API Key 不能刷新'
    : '没有 refresh 令牌，无法刷新'
}

function AdminOwnerMenuItems({
  admin,
  vm,
  actions,
  onExpiry,
  trigger,
}: {
  admin: boolean
  vm: Vm
  actions: ReturnType<typeof useVmActions>
  onExpiry: () => void
  trigger: React.RefObject<HTMLElement | null>
}) {
  if (!admin) return null
  return (
    <>
      {actions.openAssignOwner ? (
        <DropdownMenuItem
          disabled={actions.ownerBusyId === vm.id}
          onSelect={() => actions.openAssignOwner?.(vm, trigger.current)}
        >
          <UserRoundPlus />
          分配给租户
        </DropdownMenuItem>
      ) : null}
      {actions.openSupplierTag ? (
        <DropdownMenuItem
          onSelect={() => actions.openSupplierTag?.(vm, trigger.current)}
        >
          <Tag />
          标记供应商
        </DropdownMenuItem>
      ) : null}
      {actions.openSubscriptionExpiry ? (
        <DropdownMenuItem onSelect={onExpiry}>
          <CalendarClock />
          设置订阅到期
        </DropdownMenuItem>
      ) : null}
    </>
  )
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
  const actions = useVmActions()
  const perms = useVmPerms(actions.perms)
  const admin = actions.isAdmin ?? perms.admin
  const blocked = refreshBlockedReason(vm)
  const restricted = restrictionTitle(vm)
  const restrictedHint =
    restricted ||
    vm.restriction_text?.trim() ||
    (vm.restriction_reason === 'kernel_faulted'
      ? '内核故障：自动恢复预算已耗尽'
      : '当前没有冷却或熔断')
  const moreBtnRef = useRef<HTMLButtonElement>(null)
  const withTrigger = (fn?: (vm: Vm, trigger?: HTMLElement | null) => void) =>
    fn?.(vm, moreBtnRef.current)
  const moreTrigger = (
    <Tooltip>
      <TooltipTrigger asChild>
        <DropdownMenuTrigger asChild>
          <Button
            ref={moreBtnRef}
            type='button'
            size='icon'
            variant='ghost'
            className={cn(
              'relative size-7 text-muted-foreground pointer-coarse:size-9 pointer-coarse:after:min-h-11 pointer-coarse:after:min-w-11',
              className
            )}
            aria-label={`更多操作 ${vm.gemini ? vm.name || vm.id : vm.id}`}
            onClick={(e) => e.stopPropagation()}
          >
            <MoreHorizontal className='size-4' />
          </Button>
        </DropdownMenuTrigger>
      </TooltipTrigger>
      <TooltipContent>更多操作</TooltipContent>
    </Tooltip>
  )

  // 只读客户（gemini_viewer / pool_viewer）不出现任何操作入口。
  if (isReadOnlyActions(actions)) return null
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
          {moreTrigger}
          <DropdownMenuContent
            align='end'
            className='w-44'
            onClick={(e) => e.stopPropagation()}
          >
            <DropdownMenuItem onSelect={() => actions.openTest(vm)}>
              <Play className='text-[color:var(--status-ok)]' />
              连通性测试
            </DropdownMenuItem>
            <DropdownMenuItem onSelect={() => withTrigger(actions.openStats)}>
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
            {admin && actions.openPackage ? (
              <DropdownMenuItem
                onSelect={() => withTrigger(actions.openPackage)}
              >
                <Download />
                打包 JSON
              </DropdownMenuItem>
            ) : null}
            {actions.probeGeminiUsage ? (
              <DropdownMenuItem
                disabled={!canUsage || actions.probingUsageId === vm.id}
                onSelect={() => actions.probeGeminiUsage?.(vm)}
              >
                <Gauge />
                探测额度 (agy /usage)
              </DropdownMenuItem>
            ) : null}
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
            <AdminOwnerMenuItems
              admin={admin}
              vm={vm}
              actions={actions}
              trigger={moreBtnRef}
              onExpiry={() => withTrigger(actions.openSubscriptionExpiry)}
            />
            {admin && actions.reclaimOwner && canReclaimVm(vm) ? (
              <DropdownMenuItem
                disabled={actions.ownerBusyId === vm.id}
                onSelect={() => withTrigger(actions.reclaimOwner)}
              >
                <Undo2 />
                收回
              </DropdownMenuItem>
            ) : null}
            <DropdownMenuSeparator />
            {actions.enableGemini && env.auth_state === 'disabled' ? (
              <DropdownMenuItem
                disabled={actions.enablingId === vm.id}
                onSelect={() => actions.enableGemini?.(vm)}
              >
                <Play className='text-[color:var(--status-ok)]' />
                启用
              </DropdownMenuItem>
            ) : null}
            <DropdownMenuItem
              variant='destructive'
              disabled={!restricted || actions.recoveringId === vm.id}
              title={restrictedHint}
              onSelect={() => withTrigger(actions.recover)}
            >
              <RotateCcw />
              恢复状态
            </DropdownMenuItem>
            {actions.disableGemini ? (
              <DropdownMenuItem
                variant='destructive'
                disabled={
                  env.auth_state === 'disabled' || actions.disablingId === vm.id
                }
                onSelect={() => withTrigger(actions.disableGemini)}
              >
                <Ban />
                停用
              </DropdownMenuItem>
            ) : null}
            {actions.remove ? (
              <DropdownMenuItem
                variant='destructive'
                onSelect={() => withTrigger(actions.remove)}
              >
                <Trash2 />
                删除
              </DropdownMenuItem>
            ) : null}
          </DropdownMenuContent>
        </DropdownMenu>
      </>
    )
  }
  return (
    <>
      <DropdownMenu>
        {moreTrigger}
        <DropdownMenuContent
          align='end'
          className='w-44'
          onClick={(e) => e.stopPropagation()}
        >
          {perms.test ? (
            <DropdownMenuItem onSelect={() => withTrigger(actions.openTest)}>
              <Play className='text-[color:var(--status-ok)]' />
              连通性测试
            </DropdownMenuItem>
          ) : null}
          <DropdownMenuItem onSelect={() => withTrigger(actions.openStats)}>
            <BarChart3 className='text-[color:var(--tier-pro-solid)]' />
            查看统计
          </DropdownMenuItem>
          {perms.credential ? (
            <>
              <DropdownMenuItem
                onSelect={() => withTrigger(actions.openReauth)}
              >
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
          {admin && actions.openPackage ? (
            <DropdownMenuItem onSelect={() => withTrigger(actions.openPackage)}>
              <Download />
              打包 JSON
            </DropdownMenuItem>
          ) : null}
          <AdminOwnerMenuItems
            admin={admin}
            vm={vm}
            actions={actions}
            trigger={moreBtnRef}
            onExpiry={() => withTrigger(actions.openSubscriptionExpiry)}
          />
          {admin && actions.reclaimOwner && canReclaimVm(vm) ? (
            <DropdownMenuItem
              disabled={actions.ownerBusyId === vm.id}
              onSelect={() => withTrigger(actions.reclaimOwner)}
            >
              <Undo2 />
              收回
            </DropdownMenuItem>
          ) : null}
          {actions.activate ? (
            <DropdownMenuItem
              disabled={
                actions.activatingId === vm.id ||
                actions.activatingIds?.includes(vm.id) ||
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
          {perms.power ? (
            <>
              <DropdownMenuSeparator />
              <DropdownMenuItem
                onSelect={() => withTrigger(actions.openRecovery)}
              >
                <LifeBuoy />
                恢复服务
              </DropdownMenuItem>
            </>
          ) : null}
          {vm.restriction_reason !== 'kernel_faulted' || perms.power ? (
            <>
              <DropdownMenuSeparator />
              <DropdownMenuItem
                variant='destructive'
                disabled={!restricted || actions.recoveringId === vm.id}
                title={restrictedHint}
                onSelect={() => withTrigger(actions.recover)}
              >
                <RotateCcw />
                恢复状态
              </DropdownMenuItem>
            </>
          ) : null}
          {actions.reset ? (
            <DropdownMenuItem
              variant='destructive'
              onSelect={() => withTrigger(actions.reset)}
            >
              <RotateCcw />
              重置实例
            </DropdownMenuItem>
          ) : null}
          {actions.remove ? (
            <DropdownMenuItem
              variant='destructive'
              onSelect={() => withTrigger(actions.remove)}
            >
              <Trash2 />
              删除
            </DropdownMenuItem>
          ) : null}
        </DropdownMenuContent>
      </DropdownMenu>
    </>
  )
}
