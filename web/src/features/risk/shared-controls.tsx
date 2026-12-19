import { useState } from 'react'
import type {
  AggregatedDeviceBanState,
  AggregatedSessionBanState,
} from '@/types/panel-routing'
import { Check, Copy, ShieldBan, ShieldOff } from 'lucide-react'
import { toast } from 'sonner'
import { cn } from '@/lib/utils'
import { Button } from '@/components/ui/button'
import { QUICK_BAN_TIERS, formatBanStatusBadge } from './model'

export function CopyIdButton({
  value,
  label,
}: {
  value: string
  label: string
}) {
  const [copied, setCopied] = useState(false)
  const handleCopy = async () => {
    try {
      await navigator.clipboard.writeText(value)
      setCopied(true)
      toast.success(`已复制${label}`)
      window.setTimeout(() => setCopied(false), 1500)
    } catch {
      toast.error('复制失败')
    }
  }
  return (
    <button
      type='button'
      aria-label={`复制${label}`}
      title={`复制${label}`}
      onClick={handleCopy}
      className='inline-flex size-6 shrink-0 cursor-pointer items-center justify-center rounded text-muted-foreground transition-colors duration-150 hover:bg-muted hover:text-foreground focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none'
    >
      {copied ? (
        <Check
          className='size-3.5 text-[var(--status-ok)]'
          aria-hidden='true'
        />
      ) : (
        <Copy className='size-3' aria-hidden='true' />
      )}
    </button>
  )
}

const BAN_BADGE_TONE_CLASS = {
  none: 'bg-[var(--status-none-bg)] text-[var(--status-none)]',
  warn: 'bg-[var(--status-warn-bg)] text-[var(--status-warn)]',
  bad: 'bg-[var(--status-bad-bg)] text-[var(--status-bad)]',
} as const

export function BanStatusPill({
  ban,
  tierLabel,
  violations,
  nowMs,
}: {
  ban:
    | Pick<AggregatedDeviceBanState, 'active' | 'expires_at'>
    | Pick<AggregatedSessionBanState, 'active' | 'expires_at'>
    | null
    | undefined
  tierLabel?: string | null
  violations?: number
  nowMs?: number
}) {
  const badge = formatBanStatusBadge(ban, nowMs)
  const details = [
    badge.label,
    badge.active && tierLabel ? tierLabel : null,
    badge.active && violations && violations > 0 ? `${violations}次` : null,
  ]
    .filter(Boolean)
    .join(' · ')

  return (
    <span
      className={cn(
        'inline-flex items-center rounded px-1.5 py-0.5 text-[11px] font-medium whitespace-nowrap tabular-nums',
        BAN_BADGE_TONE_CLASS[badge.tone]
      )}
    >
      {details}
    </span>
  )
}

export function QuickBanActions({
  subjectLabel,
  active,
  pending,
  onBlock,
  onUnblock,
}: {
  subjectLabel: string
  active: boolean
  pending: boolean
  onBlock: (durationMinutes: number) => void
  onUnblock: () => void
}) {
  return (
    <div className='flex flex-wrap items-center gap-1'>
      {active ? (
        <Button
          type='button'
          size='sm'
          variant='outline'
          disabled={pending}
          onClick={onUnblock}
          className='h-6 cursor-pointer border-destructive/30 px-2 text-[11px] text-destructive hover:bg-destructive/10 hover:text-destructive'
        >
          <ShieldOff className='size-3' aria-hidden='true' />
          解封{subjectLabel}
        </Button>
      ) : (
        <span className='inline-flex items-center gap-0.5 rounded-md border border-border bg-muted/30 p-0.5'>
          <span className='px-1 text-[10px] text-[var(--text-tertiary)]'>
            <ShieldBan className='inline size-2.5' aria-hidden='true' /> 封
            {subjectLabel}
          </span>
          {QUICK_BAN_TIERS.map((tier) => (
            <button
              key={tier.minutes}
              type='button'
              disabled={pending}
              onClick={() => onBlock(tier.minutes)}
              className={cn(
                'cursor-pointer rounded px-1.5 py-0.5 text-[11px] font-medium transition-colors duration-150 focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none disabled:cursor-not-allowed disabled:opacity-50',
                tier.minutes === 0
                  ? 'text-[var(--status-bad)] hover:bg-[var(--status-bad-bg)]'
                  : 'text-foreground hover:bg-background'
              )}
            >
              {tier.label}
            </button>
          ))}
        </span>
      )}
    </div>
  )
}
