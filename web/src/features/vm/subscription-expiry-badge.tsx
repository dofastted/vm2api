import type { Vm } from '@/types/panel-vm'
import {
  resolveSubscriptionExpiry,
  type SubscriptionExpiryTone,
} from '@/lib/subscription-expiry'
import { cn } from '@/lib/utils'

const TONE_CLS: Record<SubscriptionExpiryTone, string> = {
  bad: 'bg-[color:var(--status-bad-bg)] text-[color:var(--status-bad)]',
  warn: 'bg-[color:var(--status-warn-bg)] text-[color:var(--status-warn)]',
  caution:
    'bg-[color:var(--status-caution-bg)] text-[color:var(--status-caution)]',
  muted: 'bg-muted text-muted-foreground',
}

export function SubscriptionExpiryBadge({
  vm,
  now,
  compact = false,
  onClick,
  className,
}: {
  vm: Vm
  now?: number
  compact?: boolean
  onClick?: () => void
  className?: string
}) {
  const info = resolveSubscriptionExpiry(vm, now)
  if (!info) return null

  const cls = cn(
    'inline-flex shrink-0 items-center rounded-[3px] font-mono leading-[1.5] tabular-nums',
    compact ? 'px-1 text-[10px]' : 'px-1.5 py-0.5 text-[11px]',
    info.tone === 'bad' || info.tone === 'warn'
      ? 'font-semibold'
      : 'font-medium',
    TONE_CLS[info.tone],
    onClick &&
      'cursor-pointer transition-opacity hover:opacity-80 focus-visible:outline-2 focus-visible:outline-offset-1 focus-visible:outline-ring',
    className
  )

  if (onClick) {
    return (
      <button
        type='button'
        data-row-stop
        data-subscription-expiry
        title={`${info.title}（点击设置）`}
        className={cls}
        onClick={(e) => {
          e.stopPropagation()
          onClick()
        }}
      >
        {info.badgeText}
      </button>
    )
  }

  return (
    <span data-subscription-expiry title={info.title} className={cls}>
      {info.badgeText}
    </span>
  )
}
