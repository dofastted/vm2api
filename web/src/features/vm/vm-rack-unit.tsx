import { memo, type KeyboardEvent, type MouseEvent } from 'react'
import type { UsageAccountRow } from '@/types/panel-usage'
import type { Vm } from '@/types/panel-vm'
import { resetCountdown } from '@/lib/fable-status'
import { fmtNum, fmtUsd } from '@/lib/format'
import { geminiAccountStatus } from '@/lib/gemini-account-status'
import { cn } from '@/lib/utils'
import {
  isRestrictedSchedule,
  restrictionBadgeText,
  vmManuallyOff,
} from '@/lib/vm-status'
import { vmCostLedger } from '@/lib/vm-usage'
import { Checkbox } from '@/components/ui/checkbox'
import { GeminiFamilyMiniStrip } from '@/features/vm/gemini-account-quota'
import { RISK_SOLID, riskFg, riskLevel } from '@/features/vm/usage-meter'
import { VmAccountIdentity } from '@/features/vm/vm-account-identity'
import type { VmPageTheme } from '@/features/vm/vm-page-theme'
import {
  BLADE_STATE_CLASS,
  BladeControls,
  GeminiSlotStatus,
  tierStyle,
  useOpenOnKey,
  VmSeats,
} from '@/features/vm/vm-rack-blade'
import {
  bladeState,
  vmWindows,
  type WindowReadout,
} from '@/features/vm/vm-rack-model'

function MiniColumn({ w, now }: { w: WindowReadout; now: number }) {
  const reset = w.reset ? resetCountdown(w.reset, now) : null
  const tip = [
    `${w.label} ${w.pct == null ? w.note || '未探测' : `${Math.round(w.pct)}%`}`,
    reset && `${reset} 后重置`,
  ]
    .filter(Boolean)
    .join(' · ')
  return (
    <span className='grid justify-items-center gap-0.5' title={tip}>
      <span
        className={cn(
          'font-mono text-[10.5px] font-semibold tabular-nums',
          w.pct == null
            ? 'text-[color:var(--text-tertiary)]'
            : riskLevel(w.pct) !== 'ok' && riskFg(w.pct)
        )}
      >
        {w.pct == null ? '—' : Math.round(w.pct)}
      </span>
      <span className='relative h-9 w-2 overflow-hidden rounded-[3px] bg-[color:var(--track)]'>
        {w.pct == null ? null : (
          <i
            className='absolute inset-x-0 bottom-0 rounded-[2px]'
            style={{
              height: `${Math.max(w.pct, 3)}%`,
              backgroundColor: RISK_SOLID[riskLevel(w.pct)],
            }}
          />
        )}
      </span>
      <span className='text-[9.5px] text-[color:var(--text-tertiary)]'>
        {w.key === 'fable' ? 'F' : w.label}
      </span>
    </span>
  )
}

const NOTE: Record<string, string> = {
  dead: '无效凭证',
  vacant: '未绑定账号',
  unprobed: '额度未探测',
}

/** 小档单元：一屏看全队。重置在竖柱悬停提示里，5H / 7D / 总计成本在总计的提示里。 */
export const VmUnit = memo(function VmUnit({
  vm,
  accounts,
  now,
  showSlotCode = true,
  theme = 'default',
  selected = false,
  onToggleSelect,
}: {
  vm: Vm
  accounts?: UsageAccountRow[]
  now: number
  showSlotCode?: boolean
  theme?: VmPageTheme
  selected?: boolean
  onToggleSelect?: (shiftKey: boolean) => void
}) {
  const open = useOpenOnKey(vm)
  const state = bladeState(vm)
  const isOps = theme === 'ops'
  const windows = vmWindows(vm, now)
  const ledger = vmCostLedger(vm, accounts)
  const total = ledger[ledger.length - 1]
  const geminiStatus = vm.gemini
    ? geminiAccountStatus(vm.gemini, vm.unschedulable_text)
    : null
  const stateNote = vm.gemini
    ? state === 'dead'
      ? geminiStatus?.blocker || geminiStatus?.authorization.text || '不可调度'
      : state === 'vacant'
        ? geminiStatus?.authorization.text || '未授权'
        : NOTE[state]
    : NOTE[state]
  const restricted = isRestrictedSchedule(vm)
  const restrictedLabel = restrictionBadgeText(vm)
  const cardInteract = onToggleSelect
    ? {
        onClick: (e: MouseEvent<HTMLElement>) => {
          e.preventDefault()
          onToggleSelect(e.shiftKey)
        },
        onKeyDown: (e: KeyboardEvent<HTMLElement>) => {
          if (e.target !== e.currentTarget) return
          if (e.key !== 'Enter' && e.key !== ' ') return
          e.preventDefault()
          onToggleSelect(e.shiftKey)
        },
      }
    : open
  return (
    <article
      role='button'
      tabIndex={0}
      aria-label={
        onToggleSelect
          ? `${selected ? '取消勾选' : '勾选'} ${vm.id}`
          : `查看 ${vm.id} 详情`
      }
      aria-pressed={onToggleSelect ? selected : undefined}
      style={tierStyle(vm)}
      className={cn(
        'relative grid min-h-[136px] min-w-0 cursor-pointer grid-cols-[minmax(0,1fr)_auto] grid-rows-[auto_auto_1fr_auto] gap-x-2 gap-y-1 px-2.5 ps-3 pt-2 pb-1.5 transition-colors duration-150 ease-out focus-visible:outline-2 focus-visible:outline-offset-1 focus-visible:outline-ring',
        "before:absolute before:top-2.5 before:left-0 before:h-3.5 before:w-0.5 before:rounded-r-[2px] before:bg-[color:var(--tc,transparent)] before:content-['']",
        isOps
          ? 'rounded-[8px] border border-border bg-card hover:bg-[color:var(--ops-row-hover)]'
          : 'rounded-[9px] shadow-[inset_0_0_0_1px_var(--hairline)] hover:bg-muted',
        !isOps && BLADE_STATE_CLASS[state],
        isOps &&
          state === 'dead' &&
          'bg-[color:color-mix(in_oklch,var(--status-bad-bg)_28%,var(--card))]',
        vmManuallyOff(vm) && 'opacity-80',
        selected && 'bg-primary/[0.05] ring-2 ring-primary'
      )}
      {...cardInteract}
    >
      <div
        className={cn('min-w-0', onToggleSelect ? 'col-span-1' : 'col-span-2')}
      >
        <VmAccountIdentity
          vm={vm}
          now={now}
          showSlotCode={showSlotCode}
          theme={theme}
        />
      </div>
      {onToggleSelect ? (
        <span
          className='shrink-0 self-start pt-0.5'
          onClick={(e) => e.stopPropagation()}
          onKeyDown={(e) => e.stopPropagation()}
        >
          <Checkbox
            checked={selected}
            tabIndex={-1}
            aria-label={`选择 ${vm.name || vm.id}`}
            onClick={(e) => {
              e.stopPropagation()
              onToggleSelect(e.shiftKey)
            }}
          />
        </span>
      ) : null}
      {vm.gemini ? (
        <div className='col-span-2 grid min-w-0 gap-0.5'>
          <GeminiSlotStatus vm={vm} inline />
          <GeminiFamilyMiniStrip
            vm={vm}
            now={now}
            theme={theme}
            className='flex-wrap'
          />
        </div>
      ) : restricted && state !== 'dead' ? (
        <div className='col-span-2 min-w-0'>
          <span
            className='inline-flex max-w-full items-center truncate rounded bg-[color:var(--status-caution-bg)] px-1.5 py-0.5 text-[10px] font-medium text-[color:var(--status-caution)]'
            title={`受限 · ${restrictedLabel || '受限'}`}
          >
            受限 · {restrictedLabel || '受限'}
          </span>
        </div>
      ) : null}
      {state === 'live' && windows.length > 0 ? (
        <span className='flex items-end gap-1.5'>
          {windows.map((w) => (
            <MiniColumn key={w.key} w={w} now={now} />
          ))}
        </span>
      ) : state === 'live' && vm.gemini?.auth_method === 'api_key' ? (
        <span className='self-center text-[11px] text-muted-foreground'>
          API Key · {vm.gemini.models.length} 模型
        </span>
      ) : (
        <span
          className={cn(
            'self-center truncate text-[11px] text-muted-foreground',
            state === 'dead' && 'text-[color:var(--status-bad)]',
            state === 'unprobed' &&
              !vm.gemini &&
              'text-[color:var(--status-caution)]'
          )}
          title={stateNote}
        >
          {stateNote}
        </span>
      )}
      {total.cost || total.tokens ? (
        <span
          className='grid gap-px self-end border-l border-[color:color-mix(in_oklch,var(--tc,var(--border))_55%,transparent)] ps-2 text-right'
          title={ledger
            .map(
              (r) => `${r.label} ${fmtUsd(r.cost, 2)} · ${fmtNum(r.tokens)} tok`
            )
            .join('\n')}
        >
          <b className='text-[13px] font-[640] tracking-[-0.015em] text-[color:var(--tf,var(--foreground))] tabular-nums'>
            {fmtUsd(total.cost, 0)}
          </b>
          <span className='font-mono text-[10.5px] text-muted-foreground tabular-nums'>
            {fmtNum(total.tokens)}
          </span>
        </span>
      ) : null}
      <div className='hairline-t col-span-2 mt-0.5 flex min-w-0 items-center gap-1 pt-1 text-[10.5px] text-muted-foreground'>
        <VmSeats vm={vm} compact />
        <BladeControls vm={vm} />
      </div>
    </article>
  )
})
