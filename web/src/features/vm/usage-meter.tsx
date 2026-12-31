import type { Vm } from '@/types/panel-vm'
import { fableState } from '@/lib/fable-status'
import { cn } from '@/lib/utils'
import { isCodexVm } from '@/lib/vm-kind'

export type RiskLevel = 'ok' | 'caution' | 'warn' | 'bad'

export function riskLevel(value: number): RiskLevel {
  if (value >= 100) return 'bad'
  if (value >= 85) return 'warn'
  if (value >= 70) return 'caution'
  return 'ok'
}

export const RISK_SOLID: Record<RiskLevel, string> = {
  ok: 'var(--status-ok-solid)',
  caution: 'var(--status-caution-solid)',
  warn: 'var(--status-warn-solid)',
  bad: 'var(--status-bad-solid)',
}

const RISK_TEXT: Record<RiskLevel, string> = {
  ok: 'text-[color:var(--status-ok)]',
  caution: 'text-[color:var(--status-caution)]',
  warn: 'text-[color:var(--status-warn)]',
  bad: 'text-[color:var(--status-bad)]',
}

export function riskFg(value: number): string {
  return RISK_TEXT[riskLevel(value)]
}

export function UsageMeter({
  value,
  size = 'md',
  ticks = size === 'md',
  className,
}: {
  value: number
  size?: 'sm' | 'md'
  ticks?: boolean
  className?: string
}) {
  const level = riskLevel(value)
  const solid = RISK_SOLID[level]
  const width = value > 0 ? Math.min(100, Math.max(1.5, value)) : 0
  return (
    <div
      role='meter'
      aria-valuemin={0}
      aria-valuemax={100}
      aria-valuenow={Math.round(value)}
      className={cn(
        'relative w-full overflow-hidden rounded-full track-recessed',
        size === 'sm' ? 'h-[5px]' : 'h-2',
        className
      )}
    >
      <div
        className='absolute inset-y-0 left-0 rounded-full motion-safe:transition-[width] motion-safe:duration-500 motion-safe:ease-[cubic-bezier(0.16,1,0.3,1)]'
        style={{
          width: `${width}%`,
          backgroundImage: `linear-gradient(90deg, color-mix(in oklch, ${solid} 42%, transparent), ${solid})`,
        }}
      >
        {level === 'bad' ? (
          <span className='absolute inset-0 meter-capped' aria-hidden='true' />
        ) : null}
      </div>
      {ticks ? (
        <>
          <span
            className='absolute inset-y-0 left-[70%] w-px bg-foreground/25'
            aria-hidden='true'
          />
          <span
            className='absolute inset-y-0 left-[85%] w-px bg-foreground/25'
            aria-hidden='true'
          />
        </>
      ) : null}
    </div>
  )
}

export type FableRow =
  { kind: 'bar'; pct: number } | { kind: 'note'; text: string }

export function fableRow(vm: Vm): FableRow | null {
  if (!vm.has_token || isCodexVm(vm)) return null
  const st = fableState(vm)
  if (st.usedPct != null) return { kind: 'bar', pct: st.usedPct }
  return { kind: 'note', text: st.tone.text }
}
