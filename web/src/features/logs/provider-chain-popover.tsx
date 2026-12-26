import { useRef } from 'react'
import type { ProviderChainItem, UsageLogRow } from '@/types/panel-usage-logs'
import { CheckCircle, InfoIcon, Link2, RefreshCw, XCircle } from 'lucide-react'
import { formatDuration } from '@/lib/usage-format'
import { cn } from '@/lib/utils'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import {
  Popover,
  PopoverContent,
  PopoverTrigger,
} from '@/components/ui/popover'
import { LOG_FOCUS_RING, TooltipButton } from './log-cells'
import {
  chainItemName,
  chainItemStatus,
  effectiveMultiplier,
  finalProviderName,
  isInFlightLog,
  isStickySelectionReason,
  isSuccessStatus,
  livePhaseLabel,
  liveProviderName,
  multiplierBadgeClass,
  providerDotClass,
  resolveLiveMeta,
  selectionReasonLabel,
  terminalStateLabel,
  type ChainItemStatus,
} from './log-display'

const STATUS_STYLE: Record<
  ChainItemStatus,
  { icon: typeof CheckCircle; color: string; bg: string }
> = {
  success: {
    icon: CheckCircle,
    color: 'text-emerald-600',
    bg: 'bg-emerald-50 dark:bg-emerald-950/30',
  },
  failure: {
    icon: XCircle,
    color: 'text-rose-600',
    bg: 'bg-rose-50 dark:bg-rose-950/30',
  },
  pending: {
    icon: RefreshCw,
    color: 'text-slate-500',
    bg: 'bg-slate-50 dark:bg-slate-800/50',
  },
}

function UpstreamStatusBadge({ code }: { code: number }) {
  return (
    <Badge
      variant='outline'
      className={cn(
        'px-1 py-0 text-[10px]',
        isSuccessStatus(code)
          ? 'border-emerald-500 text-emerald-600'
          : 'border-rose-500 text-rose-600'
      )}
    >
      {code}
    </Badge>
  )
}

function attemptMeta(item: ProviderChainItem): string[] {
  const parts: string[] = []
  const reason = selectionReasonLabel(item.selectionReason)
  if (reason) parts.push(reason)
  if (item.latencyMs != null) parts.push(formatDuration(item.latencyMs))
  if (item.ttftMs != null) parts.push(`TTFT ${formatDuration(item.ttftMs)}`)
  return parts
}

const ATTEMPT_BTN_CLASS = `relative z-10 flex min-h-6 w-full min-w-0 cursor-help items-center rounded-xs text-left ${LOG_FOCUS_RING}`

/** 单次请求：表格仅展示短编号（带平台色点），邮箱/展示名/ID 放悬停 tooltip。 */
function SingleAttempt({
  name,
  row,
  item,
}: {
  name: string
  row: UsageLogRow
  item: ProviderChainItem | undefined
}) {
  const sticky = isStickySelectionReason(item?.selectionReason)
  const dot = providerDotClass(name)
  const email =
    item?.vmEmail || row.vmEmail || item?.providerName || row.providerName
  const displayName = item?.vmDisplayName || row.vmDisplayName
  const rawVmId = item?.vmId || row.vmId
  return (
    <TooltipButton
      delayDuration={300}
      side='bottom'
      align='start'
      contentClassName='max-w-[320px]'
      buttonClassName={`${ATTEMPT_BTN_CLASS} gap-1.5`}
      content={
        <div className='space-y-1.5'>
          <div className='flex items-center gap-1.5 text-xs font-medium'>
            <span className='font-mono'>{name}</span>
            {displayName && displayName !== name && displayName !== email ? (
              <span className='opacity-75'>· {displayName}</span>
            ) : null}
          </div>
          {item?.upstreamStatus ? (
            <div className='flex items-center gap-1'>
              <UpstreamStatusBadge code={item.upstreamStatus} />
            </div>
          ) : null}
          <div className='grid grid-cols-2 gap-x-3 gap-y-1 text-[11px]'>
            {email ? (
              <span className='col-span-2 break-all'>
                <span className='opacity-70'>账号 </span>
                {email}
              </span>
            ) : null}
            {rawVmId && rawVmId !== name ? (
              <span className='col-span-2 font-mono text-[10px] break-all opacity-75'>
                ID {rawVmId}
              </span>
            ) : null}
            {item && selectionReasonLabel(item.selectionReason) ? (
              <span>
                <span className='opacity-70'>选择方式 </span>
                {selectionReasonLabel(item.selectionReason)}
              </span>
            ) : null}
            {item?.latencyMs != null ? (
              <span>
                <span className='opacity-70'>耗时 </span>
                {formatDuration(item.latencyMs)}
              </span>
            ) : null}
            {item?.queueWaitMs != null ? (
              <span>
                <span className='opacity-70'>排队 </span>
                {formatDuration(item.queueWaitMs)}
              </span>
            ) : null}
            {item?.waitMs ? (
              <span>
                <span className='opacity-70'>调度总耗时 </span>
                {formatDuration(item.waitMs)}
              </span>
            ) : null}
          </div>
        </div>
      }
    >
      {dot ? (
        <span
          aria-hidden='true'
          className={cn('h-1.5 w-1.5 shrink-0 rounded-full', dot)}
        />
      ) : null}
      <span className='logs-text-mono min-w-0 truncate font-mono'>{name}</span>
      {sticky ? (
        <Link2
          className='h-3 w-3 shrink-0 text-violet-500'
          aria-hidden='true'
        />
      ) : null}
    </TooltipButton>
  )
}

/**
 * 虚拟机单元格 + 决策链 popover（hub `ProviderChainPopover` 的串行重试分支）。
 * vm2api 的每条 request_attempts 都是一次真实上游请求，按 attemptNumber 排序。
 */
export function ProviderChainPopover({
  row,
  onChainItemClick,
}: {
  row: UsageLogRow
  onChainItemClick: (
    index: number,
    event?: React.MouseEvent<HTMLButtonElement>,
    popoverTriggerEl?: HTMLButtonElement | null
  ) => void
}) {
  const triggerRef = useRef<HTMLButtonElement>(null)
  const chain = row.providerChain ?? []
  const name = finalProviderName(row)
  const dot = providerDotClass(name)
  if (chain.length <= 1) {
    return <SingleAttempt name={name} row={row} item={chain[0]} />
  }

  return (
    <Popover>
      <PopoverTrigger asChild>
        <Button
          ref={triggerRef}
          type='button'
          variant='ghost'
          className='relative z-10 h-auto min-h-6 w-full min-w-0 p-0 font-normal hover:bg-transparent'
          aria-label={`${name} - ${chain.length}次`}
        >
          <span className='flex w-full min-w-0 items-center gap-1'>
            {dot ? (
              <span
                aria-hidden='true'
                className={cn('h-1.5 w-1.5 shrink-0 rounded-full', dot)}
              />
            ) : null}
            <span className='logs-text-mono min-w-0 truncate font-mono'>
              {name}
            </span>
            <Badge variant='secondary' className='shrink-0 px-1 text-[10px]'>
              {chain.length}次
            </Badge>
            <InfoIcon
              className='h-3 w-3 shrink-0 text-muted-foreground'
              aria-hidden='true'
            />
          </span>
        </Button>
      </PopoverTrigger>
      {/* z-[80]: sit above fullscreen log view (z-[70]) while staying below LogDetailDialog (z-[90]). */}
      <PopoverContent
        className='z-[80] w-[360px] max-w-[calc(100vw-2rem)] p-0'
        align='start'
      >
        <div className='border-b p-3'>
          <div className='flex items-center justify-between'>
            <h4 className='flex items-center gap-1.5 text-sm font-semibold'>
              虚拟机决策链
            </h4>
            <Badge variant='outline' className='text-[10px]'>
              {chain.length} 次
            </Badge>
          </div>
        </div>
        <div className='max-h-[300px] space-y-0 overflow-y-auto p-3'>
          {chain.map((item, index) => {
            const style = STATUS_STYLE[chainItemStatus(item)]
            const Icon = style.icon
            const isLast = index === chain.length - 1
            const terminal = terminalStateLabel(item.terminalState)
            return (
              <button
                key={`${item.attemptNumber}-${index}`}
                type='button'
                className={`relative -m-1 flex w-[calc(100%+0.5rem)] cursor-pointer gap-2 rounded-md p-1 text-left transition-colors hover:bg-muted/50 ${LOG_FOCUS_RING}`}
                onClick={(event) =>
                  onChainItemClick(index, event, triggerRef.current)
                }
              >
                <div className='flex flex-col items-center'>
                  <div
                    className={cn(
                      'flex h-6 w-6 shrink-0 items-center justify-center rounded-full border',
                      style.bg
                    )}
                  >
                    <Icon
                      className={cn('h-3 w-3', style.color)}
                      aria-hidden='true'
                    />
                  </div>
                  {!isLast ? (
                    <div className='min-h-[8px] w-0.5 flex-1 bg-border' />
                  ) : null}
                </div>
                <div className={cn('min-w-0 flex-1 pb-3', isLast && 'pb-0')}>
                  <div className='flex items-center gap-2'>
                    <span
                      className='truncate font-mono text-xs font-medium'
                      title={
                        [item.vmEmail || item.providerName, item.vmId]
                          .filter(Boolean)
                          .join(' · ') || undefined
                      }
                    >
                      {chainItemName(item)}
                    </span>
                    {item.upstreamStatus ? (
                      <UpstreamStatusBadge code={item.upstreamStatus} />
                    ) : terminal ? (
                      <span className='text-[10px] text-muted-foreground'>
                        {terminal}
                      </span>
                    ) : null}
                  </div>
                  {attemptMeta(item).length ? (
                    <p className='mt-0.5 line-clamp-1 text-[11px] text-muted-foreground'>
                      {attemptMeta(item).join(' · ')}
                    </p>
                  ) : null}
                </div>
              </button>
            )
          })}
        </div>
        <div className='border-t bg-muted/30 p-2'>
          <p className='text-center text-[10px] text-muted-foreground'>
            点击步骤查看详情
          </p>
        </div>
      </PopoverContent>
    </Popover>
  )
}

function MultiplierBadge({ multiplier }: { multiplier: number | null }) {
  if (multiplier == null) return null
  return (
    <Badge
      variant='outline'
      className={cn(
        'shrink-0 px-1 py-0 text-[10px]',
        multiplierBadgeClass(multiplier)
      )}
      title='分组倍率'
    >
      x{multiplier.toFixed(2)}
    </Badge>
  )
}

/** 供应商列：被拦截 chip → 进行中实时节点 → 决策链 + 分组倍率 chip。 */
export function ProviderCell({
  row,
  onChainItemClick,
}: {
  row: UsageLogRow
  onChainItemClick: (
    index: number,
    event?: React.MouseEvent<HTMLButtonElement>,
    popoverTriggerEl?: HTMLButtonElement | null
  ) => void
}) {
  if (row.blockedBy) {
    return (
      <span
        className='logs-text-body inline-flex items-center gap-1 rounded-md bg-orange-100 px-2 py-1 font-medium text-orange-700 dark:bg-orange-950 dark:text-orange-300'
        title={row.blockedReason ?? row.blockedBy}
      >
        <span className='h-1.5 w-1.5 rounded-full bg-orange-600 dark:bg-orange-400' />
        被拦截
      </span>
    )
  }
  const multiplier = effectiveMultiplier(row.groupCostMultiplier)
  if (isInFlightLog(row)) {
    const live = resolveLiveMeta(row)
    const chain = row.providerChain ?? []
    const activeName = liveProviderName(row)
    const attempts =
      live.attemptCount ?? (chain.length > 0 ? chain.length : null)
    return (
      <div className='flex min-w-0 flex-col items-start gap-0.5'>
        <div className='flex w-full min-w-0 items-center gap-1.5 overflow-hidden'>
          <span className='relative flex h-2 w-2 shrink-0'>
            <span className='absolute inline-flex h-full w-full animate-ping rounded-full bg-sky-400 opacity-75 motion-reduce:animate-none' />
            <span className='relative inline-flex h-2 w-2 rounded-full bg-sky-500' />
          </span>
          <div className='min-w-0 flex-1 overflow-hidden'>
            {chain.length > 1 ? (
              <ProviderChainPopover
                row={row}
                onChainItemClick={onChainItemClick}
              />
            ) : (
              <TooltipButton
                delayDuration={300}
                side='bottom'
                align='start'
                contentClassName='max-w-[320px] space-y-1 text-xs'
                buttonClassName={`${ATTEMPT_BTN_CLASS} gap-1`}
                content={
                  <>
                    <div className='font-medium'>{activeName}</div>
                    <div className='text-[11px] opacity-80'>
                      阶段：{livePhaseLabel(live.phase)}
                      {attempts != null && attempts > 0
                        ? ` · 第 ${attempts} 次尝试`
                        : ''}
                    </div>
                    {row.providerName || live.accountId ? (
                      <div className='text-[11px] opacity-80'>
                        账号：{row.providerName || live.accountId}
                      </div>
                    ) : null}
                  </>
                }
              >
                <span className='logs-text-mono min-w-0 truncate font-mono'>
                  {activeName}
                </span>
                {attempts != null && attempts > 1 ? (
                  <Badge
                    variant='secondary'
                    className='shrink-0 px-1 text-[10px]'
                  >
                    第{attempts}次
                  </Badge>
                ) : null}
              </TooltipButton>
            )}
          </div>
          <MultiplierBadge multiplier={multiplier} />
        </div>
      </div>
    )
  }
  return (
    <div className='flex min-w-0 flex-col items-start gap-0.5'>
      <div className='flex w-full min-w-0 items-center gap-1 overflow-hidden'>
        <div className='min-w-0 flex-1 overflow-hidden'>
          <ProviderChainPopover row={row} onChainItemClick={onChainItemClick} />
        </div>
        <MultiplierBadge multiplier={multiplier} />
      </div>
    </div>
  )
}
