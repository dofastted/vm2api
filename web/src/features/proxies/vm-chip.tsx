import { Link } from '@tanstack/react-router'
import type { Vm } from '@/types/panel-vm'
import { GripVertical } from 'lucide-react'
import { cn } from '@/lib/utils'
import {
  slotCodeOf,
  slotCustomName,
  slotDisplayTitle,
  slotRawEmail,
} from '@/lib/vm-kind'
import { Button } from '@/components/ui/button'
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from '@/components/ui/tooltip'

/** 槽位拖拽的 dataTransfer 类型。自定义 MIME，避免和文本拖拽混淆。 */
export const VM_DRAG_TYPE = 'application/x-vm2api-vm'

const DOT: Record<'ok' | 'bad' | 'none', string> = {
  ok: 'var(--status-ok-solid)',
  bad: 'var(--status-bad-solid)',
  none: 'var(--status-none)',
}

function UnlinkIcon() {
  return (
    <svg
      xmlns='http://www.w3.org/2000/svg'
      viewBox='0 0 24 24'
      fill='none'
      stroke='currentColor'
      strokeWidth='2'
      strokeLinecap='round'
      strokeLinejoin='round'
      aria-hidden='true'
      className='size-3'
    >
      <path d='m18.84 12.25 1.72-1.71h-.02a5.004 5.004 0 0 0-.12-7.07 5.006 5.006 0 0 0-6.95 0l-1.72 1.71' />
      <path d='m5.17 11.75-1.71 1.71a5.004 5.004 0 0 0 .12 7.07 5.006 5.006 0 0 0 6.95 0l1.71-1.71' />
      <line x1='8' x2='8' y1='2' y2='5' />
      <line x1='2' x2='5' y1='8' y2='8' />
      <line x1='16' x2='16' y1='19' y2='22' />
      <line x1='19' x2='22' y1='16' y2='16' />
    </svg>
  )
}

/**
 * 槽位小片：名字链到槽位详情，整片可拖去别的代理行换绑。
 * 圆点只表达「这台槽位出站是否被拒」：有凭证无代理为红，其余中性。
 */
export function VmChip({
  vm,
  vmId,
  tone,
  disabled,
  compact = false,
  onUnbind,
  onDragChange,
}: {
  vm?: Vm
  /** 槽位已不在舰队里（残留绑定）时仍要展示 id。 */
  vmId?: string
  tone: 'ok' | 'bad' | 'none'
  disabled?: boolean
  /** 表格行内用：去掉拖拽把手，整片仍可拖。 */
  compact?: boolean
  onUnbind?: () => void
  onDragChange: (vmId: string) => void
}) {
  const id = vm?.id || vmId || ''
  const code = vm ? slotCodeOf(vm) : ''
  const email = vm ? slotRawEmail(vm) : ''
  const name = vm ? slotDisplayTitle(vm) : id
  const custom = vm ? slotCustomName(vm) : ''
  const tip =
    Array.from(new Set([code, email, custom, id].filter(Boolean))).join(
      ' · '
    ) || undefined
  return (
    <span
      draggable={!disabled}
      onDragStart={(e) => {
        e.dataTransfer.setData(VM_DRAG_TYPE, id)
        e.dataTransfer.setData('text/plain', name)
        e.dataTransfer.effectAllowed = 'move'
        onDragChange(id)
      }}
      onDragEnd={() => onDragChange('')}
      title={tip}
      className={cn(
        'group/chip inline-flex h-6 max-w-full min-w-0 items-center gap-1 rounded-md border bg-background text-xs transition-colors max-md:h-11 max-md:shrink-0',
        compact ? 'ps-1.5' : 'ps-1',
        onUnbind ? 'pe-0' : 'pe-1.5',
        !disabled &&
          'cursor-grab hover:border-foreground/25 active:cursor-grabbing'
      )}
    >
      {compact ? null : (
        <GripVertical
          aria-hidden='true'
          className='size-3 shrink-0 text-muted-foreground/50 group-hover/chip:text-muted-foreground'
        />
      )}
      <span
        aria-hidden='true'
        className='size-1.5 shrink-0 rounded-full'
        style={{ backgroundColor: DOT[tone] }}
      />
      {code && code !== name ? (
        <span className='shrink-0 font-mono text-[10px] text-muted-foreground tabular-nums'>
          {code}
        </span>
      ) : null}
      {vm ? (
        <Link
          to='/vm/$id'
          params={{ id }}
          draggable={false}
          className='relative inline-flex h-6 max-w-full min-w-6 flex-1 items-center underline-offset-2 hover:underline max-md:h-11 pointer-coarse:min-w-11 pointer-coarse:after:absolute pointer-coarse:after:inset-x-0 pointer-coarse:after:top-1/2 pointer-coarse:after:min-h-11 pointer-coarse:after:-translate-y-1/2'
        >
          <span className='min-w-0 truncate'>{name}</span>
        </Link>
      ) : (
        <span
          className='max-w-full min-w-6 flex-1 truncate text-muted-foreground'
          title='槽位已不存在'
        >
          {name}
        </span>
      )}
      {onUnbind ? (
        <Tooltip>
          <TooltipTrigger asChild>
            <Button
              type='button'
              size='icon'
              variant='destructive-outline'
              aria-label={`解绑 ${name}`}
              disabled={disabled}
              onClick={onUnbind}
              className='relative ms-1.5 size-6 shrink-0 rounded-sm shadow-none pointer-coarse:ms-3 [&_svg]:size-3'
            >
              <UnlinkIcon />
            </Button>
          </TooltipTrigger>
          <TooltipContent>解绑槽位</TooltipContent>
        </Tooltip>
      ) : null}
    </span>
  )
}
