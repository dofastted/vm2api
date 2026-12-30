import type { UsageAccountRow } from '@/types/panel-usage'
import type { CredentialLifecycleSummary, Vm } from '@/types/panel-vm'
import {
  expiresAtToMs,
  fmtResetClock,
  resetCountdown,
} from '@/lib/fable-status'
import { fmtNum, fmtUsd } from '@/lib/format'
import { cn } from '@/lib/utils'
import {
  credentialLifecycleTooltip,
  vmCostLedger,
  vmTotalRequests,
} from '@/lib/vm-usage'
import { Progress } from '@/components/ui/progress'

export function VmLifetimeMetric({
  vm,
  lifecycle = vm.credential_lifecycle,
  accounts,
  label = '全生命周期总消耗',
  className,
}: {
  vm: Vm
  lifecycle?: CredentialLifecycleSummary | null
  accounts?: UsageAccountRow[]
  label?: string
  className?: string
}) {
  const current = { ...vm, credential_lifecycle: lifecycle }
  const [, , total] = vmCostLedger(current, accounts)
  const requests = vmTotalRequests(current, accounts)
  return (
    <div
      className={cn('min-w-0', className)}
      title={
        current.lifetime_usage && current.billing_restarted !== true
          ? total.note
          : lifecycle
            ? credentialLifecycleTooltip(lifecycle)
            : total.note
      }
    >
      <div className='text-xs text-muted-foreground'>{label}</div>
      <div className='mt-0.5 text-lg font-semibold tabular-nums'>
        {fmtUsd(total.cost, 2)}
      </div>
      <div className='text-[11px] text-muted-foreground tabular-nums'>
        {requests > 0 ? `${fmtNum(requests)} req · ` : ''}
        {fmtNum(total.tokens)} tok · {total.label}
      </div>
    </div>
  )
}

export function Field({
  label,
  children,
  compact = false,
}: {
  label: string
  children: React.ReactNode
  compact?: boolean
}) {
  return (
    <div
      className={cn(
        'grid grid-cols-1 items-start gap-1 text-sm sm:grid-cols-[6.5rem_1fr] sm:gap-3',
        compact ? 'py-1' : 'py-1.5'
      )}
    >
      <div className='text-xs text-muted-foreground sm:text-sm'>{label}</div>
      <div className='min-w-0 [overflow-wrap:anywhere] break-words'>
        {children}
      </div>
    </div>
  )
}

/** 用量/剩余条。颜色只在异常档出现，健康填充走主色；`gate` 画出配额闸线。 */
export function Meter({
  label,
  value,
  hint,
  kind = 'used',
  gate,
}: {
  label: string
  value: number | null
  hint?: string
  kind?: 'used' | 'remain'
  /** 闸线百分比（0–100），到这里写成受限并切号。 */
  gate?: number
}) {
  const p = Math.max(0, Math.min(100, Number(value) || 0))
  const anomaly =
    kind === 'remain'
      ? p <= 15
        ? 'bad'
        : p <= 30
          ? 'caution'
          : null
      : p >= 100
        ? 'bad'
        : p >= 95
          ? 'warn'
          : p >= 85
            ? 'caution'
            : null
  const bar =
    anomaly === 'bad'
      ? 'bg-[color:var(--status-bad)]'
      : anomaly === 'warn'
        ? 'bg-[color:var(--status-warn)]'
        : anomaly === 'caution'
          ? 'bg-[color:var(--status-caution)]'
          : 'bg-primary'
  return (
    <div className='space-y-1'>
      <div className='flex items-baseline justify-between gap-2'>
        <span className='text-xs text-muted-foreground'>{label}</span>
        <span className='text-sm font-semibold tabular-nums'>
          {value == null ? '—' : `${p.toFixed(0)}%`}
          {gate != null ? (
            <span className='ml-1 text-[11px] font-normal text-muted-foreground'>
              / 闸 {Math.round(gate)}%
            </span>
          ) : null}
        </span>
      </div>
      <div className='relative'>
        {value == null ? (
          <div aria-hidden className='h-1.5 rounded-full bg-muted' />
        ) : (
          <Progress value={p} className='h-1.5' indicatorClassName={bar} />
        )}
        {gate != null ? (
          <span
            aria-hidden
            title={`闸线 ${Math.round(gate)}%`}
            className='absolute -top-0.5 h-2.5 w-0.5 -translate-x-1/2 rounded-full bg-foreground/80'
            style={{ left: `${Math.max(0, Math.min(100, gate))}%` }}
          />
        ) : null}
      </div>
      {hint ? (
        <p className='text-[11px] leading-4 text-muted-foreground'>{hint}</p>
      ) : null}
    </div>
  )
}

export function quotaWindowHint(
  usedPct: number,
  resetAt: unknown,
  now: number
): string {
  const remain = Math.max(0, Math.min(100, 100 - (Number(usedPct) || 0)))
  const bits = [`剩余 ${remain.toFixed(0)}%`]
  const clock = fmtResetClock(resetAt)
  const cd = resetCountdown(resetAt, now)
  if (clock) bits.push(`重置 ${clock}`)
  if (cd) bits.push(cd)
  return bits.join(' · ')
}

/** 重置时刻：绝对时间 + 分钟精度倒计时。后端给的是秒级 epoch 串，
    `fmtExpiresAt` 解析不了会回显原始数字，这里走 `expiresAtToMs`。 */
export function ResetAt({ value, now }: { value: unknown; now: number }) {
  const at = expiresAtToMs(value)
  const cd = resetCountdown(value, now)
  if (!at) return <span>{value ? String(value) : '—'}</span>
  return (
    <span className='tabular-nums'>
      {new Date(at).toLocaleString()}
      {cd ? <span className='ml-1.5 text-muted-foreground'>· {cd}</span> : null}
    </span>
  )
}
