import { lazy, Suspense, useState } from 'react'
import { Link } from '@tanstack/react-router'
import type {
  OpenAiDegradedConfig,
  PluginSlotState,
} from '@/types/panel-plugins'
import {
  CheckCircle2,
  ChevronDown,
  CircleAlert,
  CircleDashed,
  CircleX,
  ImageIcon,
  Play,
  Unlock,
} from 'lucide-react'
import { fmtAgo, fmtIn } from '@/lib/format'
import { cn } from '@/lib/utils'
import { Button } from '@/components/ui/button'
import { Progress } from '@/components/ui/progress'
import { Skeleton } from '@/components/ui/skeleton'
import {
  DEGRADATION_EN,
  DEGRADATION_LABEL,
  DEGRADATION_TONE,
  activeRecoveryWarmup,
  degradationKey,
} from '@/features/vm/openai-degradation-state'
import {
  actionText,
  fmtClock,
  probeText,
  type ProbeText,
  type ProbeTone,
} from './probe-text'
import { proxyLabel, slotGroup, vmStateLabel, weightLabel } from './slot-view'

// 展开时才下载，不占首屏。
const SlotDetail = lazy(() => import('./slot-detail'))

export type SlotListProps = {
  slots: PluginSlotState[]
  config: OpenAiDegradedConfig
  /** 定时检测开着没有。 */
  enabled: boolean
  now: number
  isBusy: boolean
  probingVmId: string | null
  recoveringVmId: string | null
  onProbe: (vmId: string) => void
  onRecover: (vmId: string) => void
}

/** 容器够宽就对齐成列，窄了同一份结构排成卡片。 */
const GRID =
  '@4xl/slots:grid @4xl/slots:grid-cols-[24px_minmax(0,1fr)_92px_minmax(0,1.25fr)_132px_minmax(0,1.3fr)_88px] @4xl/slots:gap-x-3'
const NOTE = 'text-[11px] leading-4 text-muted-foreground'
const LINE = 'text-[13px] leading-[18px] break-words'
const LABEL = cn('mb-0.5 block @4xl/slots:sr-only', NOTE)

const TONE: Record<ProbeTone, [icon: typeof CircleX, color: string]> = {
  ok: [CheckCircle2, 'text-[color:var(--status-ok)]'],
  bad: [CircleX, 'text-[color:var(--status-bad)]'],
  error: [CircleAlert, 'text-[color:var(--status-warn)]'],
  none: [CircleDashed, 'text-muted-foreground'],
}

function StatusPill({ slot }: { slot: PluginSlotState }) {
  const key = slotGroup(slot)
  return (
    <span
      data-slot-degradation={key}
      title={`${DEGRADATION_EN[key]}${key === 'restricted' ? `（最近探测：${DEGRADATION_EN[degradationKey({ status: slot.status })]}）` : ''}`}
      className={cn(
        'inline-flex items-center rounded-full border px-2 py-0.5 text-xs font-semibold whitespace-nowrap',
        DEGRADATION_TONE[key]
      )}
    >
      {DEGRADATION_LABEL[key]}
    </span>
  )
}

function Signals({
  slot,
  max,
  now,
}: {
  slot: PluginSlotState
  max: number
  now: number
}) {
  const count = slot.consecutive_degraded
  const label = `降智信号 ${count}/${max}`
  const warmup = activeRecoveryWarmup(slot, now)
  return (
    <>
      <div className='w-[5.5rem] space-y-1' data-slot='signal-progress'>
        <span
          className={cn(
            NOTE,
            'block tabular-nums',
            count > 0 && 'text-foreground'
          )}
        >
          {label}
        </span>
        {count > 0 ? (
          <Progress
            value={(Math.min(count, max) / max) * 100}
            aria-label={label}
            className='h-1 bg-[color:var(--track)]'
            indicatorClassName='bg-[color:var(--status-bad)]'
          />
        ) : null}
      </div>
      {warmup ? (
        <span
          data-slot-recovery-warmup='true'
          className={cn(
            NOTE,
            'block font-medium text-sky-700 tabular-nums dark:text-sky-300'
          )}
        >
          恢复预热中（并发 {warmup.maxConcurrency}，剩余 {warmup.remainingLabel}
          ）
        </span>
      ) : null}
      {slot.restricted && slot.image_key_available != null ? (
        <span
          data-slot-image-key={slot.image_key_available}
          className={cn(
            NOTE,
            'inline-flex items-center gap-1 whitespace-nowrap'
          )}
        >
          <ImageIcon className='size-3' aria-hidden='true' />
          {slot.image_key_available ? '生图可用' : '生图暂停'}
        </span>
      ) : null}
    </>
  )
}

function Evidence({ vmId, probe }: { vmId: string; probe: ProbeText }) {
  const { tone, text, sub, login } = probe
  const [Icon, color] = TONE[tone]
  return (
    <div className='flex min-w-0 gap-1.5' data-cell='evidence' data-tone={tone}>
      <Icon
        className={cn('mt-0.5 size-3.5 shrink-0', color)}
        aria-hidden='true'
      />
      <div className='min-w-0'>
        <p className={cn(LINE, 'font-medium', tone !== 'ok' && color)}>
          {text}
        </p>
        {sub ? <p className={cn(NOTE, 'break-words')}>{sub}</p> : null}
        {login ? (
          <Link
            to='/vm/$id'
            params={{ id: vmId }}
            className='relative inline-block rounded-xs text-[11px] leading-4 font-medium text-primary underline-offset-2 hover:underline pointer-coarse:after:absolute pointer-coarse:after:-inset-x-2 pointer-coarse:after:-inset-y-3.5'
          >
            去重新授权
          </Link>
        ) : null}
      </div>
    </div>
  )
}

function Schedule({
  slot,
  enabled,
  now,
}: {
  slot: PluginSlotState
  enabled: boolean
  now: number
}) {
  const at = slot.next_scheduled_probe_at
  const kind = !slot.scheduled_eligible
    ? 'manual'
    : enabled && at
      ? 'next'
      : 'paused'
  return (
    <p className={cn(NOTE, 'tabular-nums')} data-slot-schedule={kind}>
      {kind === 'manual'
        ? `${vmStateLabel(slot) ?? '定时不测'}，仅手动`
        : kind === 'next' && at
          ? `下次 ${fmtClock(at, now).slice(-8, -3)}，${fmtIn(at, now)}`
          : '定时已停用'}
    </p>
  )
}

function SlotRow({
  slot,
  ...p
}: Omit<SlotListProps, 'slots'> & { slot: PluginSlotState }) {
  const [open, setOpen] = useState(false)
  const { vm_id: id, last_probe_at: probedAt, updated_at: updatedAt } = slot
  const detailId = `slot-detail-${id}`
  const max = Math.max(
    1,
    slot.degraded_threshold ?? p.config.degraded_threshold
  )
  const state = vmStateLabel(slot)
  const probe = probeText(slot)
  // 手动改绑过代理的，最后一次自动切换就不是现在这条。
  const swap = slot.switches[slot.switches.length - 1]
  const recovering = p.recoveringVmId === id
  const btn =
    'h-11 flex-1 text-sm @4xl/slots:h-7 @4xl/slots:flex-none @4xl/slots:text-xs pointer-coarse:h-11'
  return (
    <li
      data-slot-row={slotGroup(slot)}
      data-vm={id}
      className={cn(
        'transition-colors duration-150',
        open ? 'bg-muted/25' : 'hover:bg-muted/20'
      )}
    >
      <div
        className={cn(
          'relative flex flex-col gap-3 px-4 py-3 @4xl/slots:py-2.5',
          GRID
        )}
      >
        <button
          type='button'
          aria-expanded={open}
          aria-controls={open ? detailId : undefined}
          aria-label={`${open ? '收起' : '展开'} ${id} 探测详情`}
          onClick={() => setOpen(!open)}
          className='absolute end-3 top-px flex h-11 min-w-11 items-center justify-end gap-1 rounded-sm text-xs text-muted-foreground hover:text-foreground focus-visible:outline-2 focus-visible:outline-ring @4xl/slots:relative @4xl/slots:inset-auto @4xl/slots:size-6 @4xl/slots:min-w-0 @4xl/slots:justify-center pointer-coarse:after:absolute pointer-coarse:after:-inset-2.5'
        >
          <span className='@4xl/slots:hidden'>{open ? '收起' : '详情'}</span>
          <ChevronDown
            aria-hidden='true'
            className={cn(
              'size-4 transition-transform duration-200 motion-reduce:transition-none',
              !open && '-rotate-90'
            )}
          />
        </button>

        <div className='min-w-0 pe-16 @4xl/slots:pe-0' data-cell='account'>
          <div className='flex flex-wrap items-center gap-x-2 gap-y-1'>
            <Link
              to='/vm/$id'
              params={{ id }}
              className='m-tap relative rounded-xs font-mono text-[13px] leading-[18px] font-medium text-primary outline-none hover:underline focus-visible:ring-2 focus-visible:ring-ring max-md:-my-2.5 pointer-coarse:after:absolute pointer-coarse:after:-inset-x-1 pointer-coarse:after:-inset-y-3.5'
            >
              {id}
              {slot.vm_name && slot.vm_name !== id ? ` (${slot.vm_name})` : ''}
            </Link>
            <span className='@4xl/slots:hidden'>
              <StatusPill slot={slot} />
            </span>
            {state ? (
              <span className='text-[11px] text-[color:var(--status-warn)]'>
                {state}
              </span>
            ) : null}
          </div>
          <p className={cn(NOTE, '[overflow-wrap:anywhere]')}>
            {slot.email || '-'}
          </p>
          <p className={NOTE} data-slot-weight={slot.schedule_level ?? 'auto'}>
            权重 {weightLabel(slot)}
          </p>
        </div>

        <div className='hidden space-y-1 @4xl/slots:block' data-cell='verdict'>
          <StatusPill slot={slot} />
          <Signals slot={slot} max={max} now={p.now} />
        </div>

        <Evidence vmId={id} probe={probe} />

        <div className='grid grid-cols-2 gap-3 @4xl/slots:contents'>
          <div className='min-w-0' data-cell='time'>
            <span className={LABEL}>探测时间</span>
            <p className={LINE}>{probedAt ? fmtAgo(probedAt, p.now) : '—'}</p>
            {probedAt ? (
              <p className={cn(NOTE, 'tabular-nums')}>
                {fmtClock(probedAt, p.now)}
              </p>
            ) : null}
            <Schedule
              slot={slot}
              enabled={p.enabled && (p.config.scheduled_probe_enabled ?? true)}
              now={p.now}
            />
          </div>
          <div className='min-w-0' data-cell='action'>
            <span className={LABEL}>最近动作与代理</span>
            <p className={LINE}>{actionText(slot, max)}</p>
            {/* 只有手动恢复不带探测，动作时间和探测时间才会不同。 */}
            {updatedAt && updatedAt !== probedAt ? (
              <p className={cn(NOTE, 'tabular-nums')}>
                {fmtAgo(updatedAt, p.now)}，{fmtClock(updatedAt, p.now)}
              </p>
            ) : null}
            <p className={cn(NOTE, 'field-host [overflow-wrap:anywhere]')}>
              {proxyLabel(slot)}
            </p>
            {swap && swap.to === slot.proxy_id ? (
              <p className={NOTE}>{fmtAgo(swap.at, p.now)}换上此代理</p>
            ) : null}
          </div>
        </div>

        <div className='flex items-end gap-4 @4xl/slots:hidden'>
          <Signals slot={slot} max={max} now={p.now} />
        </div>
        <div
          className='flex gap-1.5 @4xl/slots:flex-col @4xl/slots:gap-0.5'
          data-slot='slot-actions'
        >
          <Button
            size='sm'
            variant='outline'
            className={btn}
            data-slot-action='probe'
            disabled={p.isBusy || !p.enabled}
            loading={p.probingVmId === id}
            title={p.enabled ? undefined : '插件已停用，请先启用后再执行探测'}
            onClick={() => p.onProbe(id)}
          >
            <Play className='size-3' />
            {slotGroup(slot) === 'normal' ? '手动测试' : '立即测试'}
          </Button>
          {slot.restricted || slot.status === 'degraded' ? (
            <Button
              size='sm'
              variant='ghost'
              className={cn(btn, '@max-4xl/slots:border')}
              data-slot-action='recover'
              loading={recovering}
              onClick={() => p.onRecover(id)}
            >
              <Unlock className='size-3' />
              手动恢复
            </Button>
          ) : null}
        </div>
      </div>
      {open ? (
        <div
          id={detailId}
          className='mx-4 border-t py-3 @4xl/slots:ms-[3.25rem]'
        >
          <Suspense fallback={<Skeleton className='h-48 w-full' />}>
            <SlotDetail
              slot={slot}
              probe={probe}
              labels={{
                state,
                weight: weightLabel(slot),
                proxy: proxyLabel(slot),
              }}
              clock={(value) => fmtClock(value, p.now)}
              max={max}
              config={p.config}
              enabled={p.enabled}
              now={p.now}
            />
          </Suspense>
        </div>
      ) : null}
    </li>
  )
}

export function SlotList({ slots, ...p }: SlotListProps) {
  return (
    <div className='@container/slots border-t'>
      <div
        aria-hidden='true'
        data-slot='slot-head'
        className={cn(
          'hidden border-b bg-muted/20 px-4 py-2 text-xs font-medium text-muted-foreground',
          GRID
        )}
      >
        <span />
        <span>账号</span>
        <span>结论</span>
        <span>判断依据</span>
        <span>探测时间</span>
        <span>最近动作与代理</span>
        <span>操作</span>
      </div>
      <ul className='divide-y' aria-label='槽位列表' data-slot='slot-list'>
        {slots.map((slot) => (
          <SlotRow key={slot.vm_id} slot={slot} {...p} />
        ))}
      </ul>
    </div>
  )
}
