import {
  memo,
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  type CSSProperties,
  type KeyboardEvent,
  type MouseEvent,
  type ReactElement,
} from 'react'
import type { UsageAccountRow } from '@/types/panel-usage'
import type { Vm } from '@/types/panel-vm'
import {
  ArrowDown,
  ArrowUp,
  Ban,
  ChevronDown,
  ChevronRight,
  ChevronsDownUp,
  ChevronsUpDown,
  CircleCheck,
  CircleOff,
  ExternalLink,
  Layers,
  TriangleAlert,
  Zap,
} from 'lucide-react'
import { fmtResetClock, resetCountdown } from '@/lib/fable-status'
import { fmtNum, fmtUsd } from '@/lib/format'
import {
  geminiAccountStatus,
  geminiGoogleAccountBadge,
} from '@/lib/gemini-account-status'
import { geminiPlanLabel } from '@/lib/gemini-plan'
import { tierVisual } from '@/lib/tier-visual'
import { cn } from '@/lib/utils'
import {
  fmtHealthPct,
  HEALTH_FG,
  healthSummary,
  SLOT_BG,
  type SlotState,
} from '@/lib/vm-health'
import {
  isAutoSlotName,
  slotCodeOf,
  slotCustomName,
  slotRawEmail,
  slotUnboundLabel,
} from '@/lib/vm-kind'
import {
  availabilityStateOf,
  claudeTier,
  isRestrictedSchedule,
  localProxyOptsFromProxy,
  poolStatus,
  proxyNamedLabel,
  restrictionBadgeText,
  scheduleStateLabel,
  seatTitle,
  type ScheduleStateLabel,
  vmCredDead,
  vmManuallyOff,
  vmRequestingCount,
  vmSessionOccupancy,
} from '@/lib/vm-status'
import {
  sumVmLifetimeUsage,
  vmLifetimeCostTooltip,
  vmTodayStats,
  vmTotalCost,
} from '@/lib/vm-usage'
import { useNow } from '@/hooks/use-now'
import {
  DEFAULT_VIRTUAL_WINDOW_RECT,
  LIST_VIRTUALIZE_THRESHOLD,
  useElementScrollMargin,
  useResponsiveGridColumns,
  useWindowVirtualizer,
} from '@/hooks/use-virtualizer'
import { Button } from '@/components/ui/button'
import { Checkbox } from '@/components/ui/checkbox'
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from '@/components/ui/tooltip'
import {
  GeminiCreditsBadge,
  GeminiHeatQuotaRow,
} from '@/features/vm/gemini-account-quota'
import { OpenAiDegradationBadge } from '@/features/vm/openai-degradation-badge'
import {
  SchedulableSwitch,
  vmSchedulableProps,
} from '@/features/vm/schedulable-switch'
import { PlatformMark, SlotCodeBadge } from '@/features/vm/vm-account-identity'
import { VmActionMenu } from '@/features/vm/vm-action-menu'
import {
  isReadOnlyActions,
  useVmActions,
} from '@/features/vm/vm-actions-context'
import type { VmBatchSelection } from '@/features/vm/vm-batch-model'
import {
  vmWindows,
  ZONES,
  zoneOf,
  type VmZone,
  type WindowKey,
  type WindowReadout,
} from '@/features/vm/vm-rack-model'
import { VmRowDetail } from '@/features/vm/vm-row-detail'
import { schedulingPriorityTextClass } from '@/features/vm/vm-type-visual'
import { windowTiming } from '@/features/vm/window-timing'

const HEAT_ICON_BTN =
  'relative z-[1] inline-grid size-6 shrink-0 place-items-center rounded-[5px] text-muted-foreground transition-colors hover:bg-muted hover:text-foreground pointer-coarse:size-8 pointer-coarse:after:absolute pointer-coarse:after:top-1/2 pointer-coarse:after:left-1/2 pointer-coarse:after:size-full pointer-coarse:after:min-h-11 pointer-coarse:after:min-w-11 pointer-coarse:after:-translate-x-1/2 pointer-coarse:after:-translate-y-1/2'

function HeatStat({
  label,
  title,
  value,
  tone = 'text-foreground',
}: {
  label: string
  title: string
  value: number | string
  tone?: string
}) {
  return (
    <span className='inline-flex items-baseline gap-0.5' title={title}>
      <span>{label}</span>
      <b
        className={cn('font-mono text-[11px] font-semibold tabular-nums', tone)}
      >
        {value}
      </b>
    </span>
  )
}

function HeatTip({
  label,
  children,
}: {
  label: string
  children: ReactElement
}) {
  return (
    <Tooltip>
      <TooltipTrigger asChild>{children}</TooltipTrigger>
      <TooltipContent>{label}</TooltipContent>
    </Tooltip>
  )
}

export const SLOT_HEIGHT: Record<SlotState, string> = {
  ok: '55%',
  slow: '78%',
  down: '100%',
  none: '2px',
}

const STATE_STYLE: Record<
  ScheduleStateLabel,
  { cls: string; icon: typeof CircleCheck; zh: string }
> = {
  可用: { cls: 'text-[color:var(--status-ok)]', icon: CircleCheck, zh: '可用' },
  不可用: {
    cls: 'text-[color:var(--status-bad)]',
    icon: Ban,
    zh: '不可用',
  },
}

const WINDOW_SHORT: Record<WindowKey, string> = {
  '5h': '5H',
  '7d': '7D',
  fable: 'Fable',
}

type MatrixSortKey =
  'health' | '5h' | '7d' | 'spend' | 'today' | 'queue' | 'name'

const MATRIX_SORT_CHIPS: readonly { key: MatrixSortKey; label: string }[] = [
  { key: 'health', label: '健康' },
  { key: '5h', label: '5H 用量' },
  { key: '7d', label: '7D 用量' },
  { key: 'spend', label: '全周期总消耗' },
  { key: 'today', label: '今日请求' },
  { key: 'queue', label: '排队' },
  { key: 'name', label: '名称' },
]

const MATRIX_ASC_FIRST: ReadonlySet<MatrixSortKey> = new Set(['health', 'name'])

type CardMetrics = {
  vm: Vm
  health: number | null
  hOk: number
  hReq: number
  slots: SlotState[]
  hTone: ReturnType<typeof healthSummary>['tone']
  win: Partial<Record<WindowKey, WindowReadout>>
  today: number
  hasSeats: boolean
  seatsUsed: number | null
  seatsMax: number | null
  queue: number | null
  inflight: number | null
  spend: number
  displayName: string
}

function buildCardMetrics(
  vm: Vm,
  now: number,
  accounts?: UsageAccountRow[]
): CardMetrics {
  const win: CardMetrics['win'] = {}
  for (const w of vmWindows(vm, now)) win[w.key] = w
  const h = healthSummary(vm.health_24h)
  const email = slotRawEmail(vm)
  const customName = slotCustomName(vm)
  const code = slotCodeOf(vm)
  const nonAutoId = !code && vm.id && !isAutoSlotName(vm.id) ? vm.id : ''
  const displayName =
    email || customName || nonAutoId || code || slotUnboundLabel(vm)
  const occ = vmSessionOccupancy(vm)
  return {
    vm,
    health: h.pct,
    hOk: h.ok,
    hReq: h.req,
    slots: h.slots,
    hTone: h.tone,
    win,
    today: vmTodayStats(vm, accounts).req,
    hasSeats: occ !== null,
    seatsUsed: occ ? occ.used : null,
    seatsMax: occ ? occ.max : null,
    queue:
      vm.gemini && vm.queue_depth == null ? null : Number(vm.queue_depth) || 0,
    inflight: vm.gemini && vm.inflight == null ? null : vmRequestingCount(vm),
    spend: vmTotalCost(vm, accounts),
    displayName,
  }
}

export function useBoolFlag(key: string, fallback: boolean) {
  const [on, setOn] = useState(() => {
    try {
      const raw = localStorage.getItem(key)
      return raw == null ? fallback : raw === '1'
    } catch {
      return fallback
    }
  })
  useEffect(() => {
    try {
      localStorage.setItem(key, on ? '1' : '0')
    } catch {
      /* 隐私模式写不进去仅当前会话生效 */
    }
  }, [key, on])
  return [on, setOn] as const
}

export function compactGeminiPlanBadge(plan: string | null): string | null {
  const trimmed = String(plan || '').trim()
  if (!trimmed || trimmed === '—') return null
  return trimmed.replace(/^Google AI\s+/i, '').trim() || trimmed
}

/**
 * 方案 3（热力卡片矩阵）专用额度热块：
 * 底色深浅随用量连续加深，底边 3px 精确色条 + 竖线时间进度；
 * 同时供热力微卡（`showLabel=true`）与方案 3 紧凑表格（`showLabel=false`）复用（SSOT）。
 */
export function HeatQuotaTile({
  vm,
  windowKey,
  w,
  now,
  showLabel = true,
  compact = false,
}: {
  vm: Vm
  windowKey: WindowKey
  w: WindowReadout | undefined
  now: number
  showLabel?: boolean
  compact?: boolean
}) {
  const lb = WINDOW_SHORT[windowKey] ?? w?.label
  const heightCls = compact ? 'h-[20px]' : 'h-[22px]'

  const labelNode = showLabel ? (
    <span className='font-sans text-[9.5px] font-semibold text-muted-foreground'>
      {lb}
    </span>
  ) : null

  if (!w || w.note || w.pct == null) {
    const apiKey = !w && vm.gemini?.auth_method === 'api_key'
    const cls = !w ? 'vm-heat-q-na' : w.note ? 'vm-heat-q-warn' : 'vm-heat-q-un'
    const title = !w
      ? apiKey
        ? 'API Key 按量计费，无订阅额度窗口'
        : `这个档位没有 ${lb} 窗口`
      : w.note || `${lb} 尚未探测`
    return (
      <div
        data-heat-quota={windowKey}
        className={cn('vm-heat-q', cls, heightCls)}
        style={w?.note ? ({ '--p': 80 } as CSSProperties) : undefined}
        title={title}
      >
        {w?.note ? (
          showLabel ? (
            <span className='font-sans text-[9.5px] font-semibold'>{lb}</span>
          ) : null
        ) : (
          labelNode
        )}
        {!w ? (
          <span
            className={cn(
              'font-sans text-[10.5px] text-[color:var(--text-tertiary)]',
              !apiKey && 'min-w-0 truncate'
            )}
          >
            {apiKey ? '按量' : '不适用'}
          </span>
        ) : w.note ? (
          <>
            <span className='truncate font-sans text-[10.5px] font-semibold text-foreground'>
              {w.note}
            </span>
            <span className='vm-heat-q-bar' aria-hidden='true'>
              <i />
            </span>
          </>
        ) : (
          <>
            <span className='font-sans text-muted-foreground'>—</span>
            <span className='ml-auto min-w-0 truncate font-sans text-[10px] text-muted-foreground'>
              未探测
            </span>
          </>
        )}
      </div>
    )
  }

  const pct = Math.min(100, Math.max(0, w.pct))
  const timing = windowTiming(w, now)
  const full = pct >= 100
  const toneCls =
    pct >= 90 ? 'vm-heat-q-bad' : pct >= 70 ? 'vm-heat-q-warn' : ''
  const left = vm.has_token ? resetCountdown(w.reset, now) : null
  const eta = full ? (left ? `${left}恢复` : '已满') : left || '未开窗'
  const tip = `${w.label} 用量 ${pct.toFixed(0)}%${
    timing.elapsedPct != null
      ? ` · 时间已过 ${timing.elapsedPct.toFixed(0)}% · ${fmtResetClock(w.reset)} 重置`
      : ' · 窗口未开启'
  }`
  const style: CSSProperties = {
    '--p': Number(pct.toFixed(1)),
    ...(timing.elapsedPct != null
      ? { '--e': Number(timing.elapsedPct.toFixed(1)) }
      : {}),
  } as CSSProperties

  return (
    <div
      data-heat-quota={windowKey}
      style={style}
      title={tip}
      className={cn('vm-heat-q', heightCls, toneCls)}
    >
      {showLabel ? (
        <span className='shrink-0 font-sans text-[9.5px] font-semibold text-foreground/85'>
          {lb}
        </span>
      ) : null}
      <span
        className={cn(
          'shrink-0 text-foreground',
          pct >= 90 ? 'font-extrabold' : 'font-bold'
        )}
      >
        {pct.toFixed(0)}%
      </span>
      <span
        className={cn(
          'ml-auto min-w-0 truncate text-[10px] text-foreground/85 sm:text-[10.5px]',
          full ? 'font-bold' : 'font-medium'
        )}
      >
        {eta}
      </span>
      <span className='vm-heat-q-bar' aria-hidden='true'>
        <i />
        {timing.elapsedPct != null ? <b /> : null}
      </span>
    </div>
  )
}

const HeatCard = memo(function HeatCard({
  m,
  now,
  open,
  selected,
  showSlotCode,
  onToggleSelect,
  onToggle,
  onOpenDetail,
  onCardKeyDown,
}: {
  m: CardMetrics
  now: number
  open: boolean
  selected: boolean
  showSlotCode: boolean
  onToggleSelect?: (id: string, shiftKey: boolean) => void
  onToggle: (id: string) => void
  onOpenDetail: (vm: Vm) => void
  onCardKeyDown: (e: KeyboardEvent<HTMLButtonElement>, vm: Vm) => void
}) {
  const vm = m.vm
  const readOnly = isReadOnlyActions(useVmActions())
  const label = scheduleStateLabel(vm)
  const restricted = isRestrictedSchedule(vm)
  const restrictLabel = restrictionBadgeText(vm)
  const manuallyOff = vmManuallyOff(vm)
  const tone = poolStatus(vm)
  const breaker = restricted && tone.key === 'circuit'
  const style = STATE_STYLE[label]
  const Icon =
    label === '不可用' && manuallyOff
      ? CircleOff
      : breaker
        ? Zap
        : restricted
          ? TriangleAlert
          : style.icon
  const isMax = claudeTier(vm).key === 'max'
  const isGemini = Boolean(vm.gemini)
  const isDim = manuallyOff
  const detailId = `vm-heat-detail-${vm.id}`
  const code = slotCodeOf(vm)
  const email = slotRawEmail(vm)
  const level = Number(vm.schedule_level)
  const levelOk = Number.isInteger(level) && level >= 1 && level <= 10
  const manual = vm.schedule_level_mode === 'manual'

  const tier = tierVisual(vm)
  const planLabel = claudeTier(vm).label
  const geminiPlan = isGemini
    ? compactGeminiPlanBadge(geminiPlanLabel(vm.gemini?.account))
    : null
  const isCrag = !isGemini && (vm.resolved_dataplane ?? vm.dataplane) === 'crag'

  const geminiStatus = vm.gemini
    ? geminiAccountStatus(vm.gemini, vm.unschedulable_text)
    : null
  const googleBadge = vm.gemini ? geminiGoogleAccountBadge(vm.gemini) : null
  const reason = vm.gemini
    ? restricted && restrictLabel
      ? `受限 · ${restrictLabel}`
      : vm.restriction_text ||
        geminiStatus?.blocker ||
        (vm.gemini.auth_state === 'disabled'
          ? '已停用'
          : vm.gemini.schedulable === false
            ? '手动关闭'
            : null)
    : restricted
      ? `受限 · ${restrictLabel || tone.text}`
      : label === '不可用'
        ? manuallyOff
          ? '手动关闭'
          : vm.unschedulable_text || tone.text
        : null

  const rawProxyName = proxyNamedLabel(
    vm.proxy,
    localProxyOptsFromProxy(vm.proxy)
  )
  const proxyName = rawProxyName && rawProxyName !== '—' ? rawProxyName : null
  const projectId = vm.gemini?.account?.project_id?.trim() || null
  const metaTail = [
    email && email !== m.displayName ? email : null,
    projectId,
    proxyName,
  ]
    .filter(Boolean)
    .join(' · ')

  const cardStatusCls =
    label === '不可用' && vmCredDead(vm)
      ? 'vm-heat-card-bad'
      : restricted
        ? breaker
          ? 'vm-heat-card-breaker'
          : 'vm-heat-card-restricted'
        : isDim
          ? 'vm-heat-card-off'
          : ''

  const selectable = Boolean(onToggleSelect)
  const onCardClick = (e: MouseEvent<HTMLButtonElement>) => {
    if (String(window.getSelection?.() ?? '')) return
    if (onToggleSelect) {
      onToggleSelect(vm.id, e.shiftKey)
      return
    }
    onToggle(vm.id)
  }

  const seatsFull =
    m.seatsUsed != null &&
    m.seatsMax != null &&
    m.seatsMax > 0 &&
    m.seatsUsed >= m.seatsMax

  return (
    <div
      data-vm-heat-card={vm.id}
      className={cn(
        'vm-heat-card group relative grid content-start gap-y-1 px-2 pt-[5px] pb-[6px] pl-[11px] text-[12px]',
        isMax && 'vm-heat-card-max',
        isGemini && 'vm-heat-card-gemini',
        cardStatusCls,
        selected &&
          '[--row-bg:color-mix(in_oklab,var(--primary)_14%,var(--card))]'
      )}
    >
      <button
        type='button'
        data-vm-heat-card-trigger={vm.id}
        aria-expanded={selectable ? undefined : open}
        aria-controls={selectable ? undefined : detailId}
        aria-pressed={selectable ? selected : undefined}
        aria-label={`${m.displayName}，${style.zh}${reason ? `，${reason}` : ''}`}
        onClick={onCardClick}
        onKeyDown={(e) => onCardKeyDown(e, vm)}
        className='absolute inset-0 z-0 cursor-pointer rounded-[inherit] outline-none focus-visible:after:pointer-events-none focus-visible:after:absolute focus-visible:after:inset-0 focus-visible:after:z-[4] focus-visible:after:rounded-[inherit] focus-visible:after:border-2 focus-visible:after:border-ring'
      />
      {/* k1: 详情按钮 / 勾选 + 状态图标 + 槽位名 + 套餐/内核/Credits + 全周期总消耗 + 展开/菜单 */}
      <div className='flex min-h-5 min-w-0 flex-wrap items-center gap-x-[3px] gap-y-1 sm:h-5 sm:flex-nowrap sm:whitespace-nowrap pointer-coarse:min-h-8'>
        {onToggleSelect ? (
          <span className='relative z-[1] -ml-1 inline-flex size-6 shrink-0 items-center justify-center pointer-coarse:ml-0 pointer-coarse:size-8'>
            <Checkbox
              checked={selected}
              aria-label={`选择 ${m.displayName}`}
              onClick={(e) => {
                e.stopPropagation()
                onToggleSelect(vm.id, e.shiftKey)
              }}
            />
          </span>
        ) : readOnly ? null : (
          <HeatTip label='打开详情页（Shift+Enter）'>
            <button
              type='button'
              onClick={() => onOpenDetail(vm)}
              aria-label={`打开 ${m.displayName} 详情页`}
              className={cn(HEAT_ICON_BTN, '-ml-[5px] pointer-coarse:ml-0')}
            >
              <ExternalLink className='size-3.5' />
            </button>
          </HeatTip>
        )}
        <span
          className={cn(
            'flex min-w-0 flex-1 items-center gap-[5px] overflow-hidden',
            isDim && 'opacity-50'
          )}
        >
          <span
            title={restricted ? `${style.zh}（${reason || '受限'}）` : style.zh}
            className={cn(
              'inline-flex shrink-0 items-center',
              label === '不可用' && manuallyOff
                ? 'text-muted-foreground'
                : breaker
                  ? 'text-[color:var(--status-caution)]'
                  : restricted
                    ? 'text-[color:var(--status-warn)]'
                    : style.cls
            )}
          >
            <Icon className='size-[13px]' aria-hidden />
          </span>
          <PlatformMark vm={vm} />
          {showSlotCode && code ? <SlotCodeBadge code={code} /> : null}
          <span
            className='min-w-0 truncate font-semibold text-foreground'
            title={`${m.displayName} (${vm.id})`}
          >
            {m.displayName}
          </span>
          {isGemini ? (
            <>
              {geminiPlan ? (
                <span
                  className={cn(
                    'shrink-0 rounded-[3px] px-1 font-mono text-[9.5px] leading-[1.5] font-semibold',
                    tier.badge
                  )}
                >
                  {geminiPlan}
                </span>
              ) : null}
              <GeminiCreditsBadge vm={vm} compact theme='ops' />
            </>
          ) : (
            <>
              {planLabel && planLabel !== '—' ? (
                <span
                  className={cn(
                    'shrink-0 rounded-[3px] px-1 font-mono text-[9.5px] leading-[1.5] font-semibold',
                    isMax
                      ? 'bg-[color-mix(in_oklab,var(--ops-pro)_18%,transparent)] text-[color:var(--ops-pro)]'
                      : 'bg-muted text-muted-foreground'
                  )}
                >
                  {planLabel}
                </span>
              ) : null}
              {isCrag ? (
                <span className='shrink-0 rounded-[3px] bg-[color-mix(in_oklab,var(--ops-crag)_20%,transparent)] px-1 font-mono text-[9.5px] leading-[1.5] font-semibold text-[color:var(--ops-crag-fg)]'>
                  crag
                </span>
              ) : null}
              <OpenAiDegradationBadge vm={vm} compact />
            </>
          )}
        </span>
        <b
          className={cn(
            'mr-0.5 shrink-0 font-mono text-[12px] font-bold text-foreground tabular-nums',
            isDim && 'opacity-50'
          )}
          title={vmLifetimeCostTooltip(vm)}
        >
          {fmtUsd(m.spend, 2)}
        </b>
        <HeatTip label={open ? '收起明细（Enter）' : '展开明细（Enter）'}>
          <button
            type='button'
            aria-expanded={open}
            aria-controls={detailId}
            aria-label={`${open ? '收起' : '展开'} ${m.displayName} 明细`}
            onClick={() => onToggle(vm.id)}
            className={HEAT_ICON_BTN}
          >
            <ChevronDown
              className={cn(
                'size-3.5 transition-transform duration-150 motion-reduce:transition-none',
                open && 'rotate-180'
              )}
            />
          </button>
        </HeatTip>
        <VmActionMenu
          vm={vm}
          className='relative z-[1] pointer-coarse:size-8'
        />
      </div>

      {/* k2: 48 格 24h 健康时间线（铺满宽度）+ 成功率 + ok/req */}
      <div
        className={cn(
          'flex min-w-0 items-center gap-1.5 whitespace-nowrap',
          isDim && 'opacity-50'
        )}
      >
        <span
          role='img'
          aria-label='近 24 小时 48 格请求健康时间线'
          className='grid h-4 min-w-0 flex-1 grid-cols-[repeat(48,minmax(0,1fr))] items-end gap-px'
        >
          {m.slots.map((s, idx) => (
            <i
              key={idx}
              className='block'
              style={{ height: SLOT_HEIGHT[s], backgroundColor: SLOT_BG[s] }}
            />
          ))}
        </span>
        {m.hReq > 0 ? (
          <>
            <b
              className={cn(
                'w-11 shrink-0 text-right font-mono text-[11.5px] font-bold tabular-nums',
                HEALTH_FG[m.hTone]
              )}
              title='近 24h 成功率'
            >
              {fmtHealthPct(m.health)}
            </b>
            <span
              className='min-w-[52px] shrink-0 text-right font-mono text-[10.5px] text-muted-foreground tabular-nums'
              title={`成功 ${fmtNum(m.hOk)} / 总数 ${fmtNum(m.hReq)}`}
            >
              {m.hOk}/{m.hReq}
            </span>
          </>
        ) : (
          <span className='min-w-[56px] shrink-0 text-right text-[10.5px] text-[color:var(--text-tertiary)]'>
            24h 无请求
          </span>
        )}
      </div>

      {/* k3: 额度热块（Google 走模型族热块，标准槽走 5H / 7D / Fable 三热块） */}
      <div className={cn(isDim && 'opacity-50')}>
        {isGemini ? (
          <GeminiHeatQuotaRow vm={vm} now={now} />
        ) : (
          <div className='grid auto-cols-fr grid-flow-col gap-1'>
            {Object.keys(m.win).map((key) => (
              <HeatQuotaTile
                key={key}
                vm={vm}
                windowKey={key}
                w={m.win[key]}
                now={now}
              />
            ))}
          </div>
        )}
      </div>

      {/* k4: 调度开关 + 优先级 + 原因/代理 + 微缩数字（今/席/排/飞） */}
      <div className='flex min-h-4 min-w-0 flex-wrap items-center gap-x-1.5 gap-y-1 text-[11px] sm:h-4 sm:flex-nowrap sm:whitespace-nowrap pointer-coarse:min-h-7'>
        <SchedulableSwitch
          {...vmSchedulableProps(vm)}
          readOnly={readOnly}
          className='relative z-[1]'
        />
        <span
          className={cn(
            'shrink-0 rounded-[3px] px-1 font-mono text-[10.5px] leading-[1.45] font-bold tabular-nums',
            levelOk
              ? cn(
                  schedulingPriorityTextClass(level),
                  manual ? 'shadow-[inset_0_0_0_1px_currentColor]' : 'bg-muted'
                )
              : 'text-[color:var(--text-tertiary)]'
          )}
          title={
            levelOk
              ? `${manual ? '手动' : '自动'}优先级 P${level}`
              : '不可调度，无优先级'
          }
        >
          P{levelOk ? level : '—'}
          {levelOk && manual ? (
            <small className='ml-0.5 font-sans text-[9px] font-semibold'>
              手
            </small>
          ) : null}
        </span>
        <div
          className={cn(
            'flex min-w-0 flex-1 items-center gap-2',
            isDim && 'opacity-50'
          )}
        >
          {googleBadge ? (
            <span
              data-google-account-badge={googleBadge.kind}
              className={cn(
                'inline-flex shrink-0 items-center gap-1 rounded-[4px] border px-1.5 py-px text-[10px] leading-[1.4] font-semibold',
                googleBadge.kind === 'verification_required'
                  ? 'border-amber-500/40 bg-amber-500/12 text-amber-700 dark:text-amber-300'
                  : 'border-red-500/40 bg-red-500/12 text-red-700 dark:text-red-300'
              )}
              title={googleBadge.title}
            >
              <span>{googleBadge.label}</span>
              {googleBadge.url && googleBadge.urlLabel ? (
                <a
                  href={googleBadge.url}
                  target='_blank'
                  rel='noopener noreferrer'
                  onClick={(e) => e.stopPropagation()}
                  className='relative z-[1] inline-flex items-center gap-0.5 underline underline-offset-2 hover:opacity-80'
                >
                  {googleBadge.urlLabel}
                  <ExternalLink className='size-2.5 shrink-0' aria-hidden />
                </a>
              ) : null}
            </span>
          ) : null}
          {reason ? (
            <span
              className={cn(
                'min-w-0 flex-1 truncate',
                isDim
                  ? 'text-[color:var(--text-tertiary)]'
                  : breaker
                    ? 'text-[color:var(--status-caution)]'
                    : style.cls
              )}
              title={`${style.zh} · ${reason}`}
            >
              <b>{style.zh}</b> · {reason}
            </span>
          ) : (
            <span
              className='min-w-0 flex-1 truncate text-muted-foreground'
              title={metaTail || vm.id}
            >
              {metaTail || vm.id}
            </span>
          )}
          <span className='inline-flex shrink-0 items-baseline gap-2 text-[10.5px] text-muted-foreground'>
            <HeatStat
              label='今'
              title={`今日请求 ${fmtNum(m.today)}`}
              value={m.today}
            />
            {m.hasSeats ? (
              <HeatStat
                label='席'
                title={seatTitle(vm)}
                value={`${m.seatsUsed ?? '—'}/${m.seatsMax ?? '∞'}`}
                tone={seatsFull ? 'text-[color:var(--status-warn)]' : undefined}
              />
            ) : null}
            {m.queue != null ? (
              <HeatStat
                label='排'
                title={`排队 ${m.queue}`}
                value={m.queue}
                tone={
                  m.queue > 0 ? 'text-[color:var(--status-warn)]' : undefined
                }
              />
            ) : null}
            {m.inflight != null ? (
              <HeatStat
                label='飞'
                title={`在飞 ${m.inflight}`}
                value={m.inflight}
              />
            ) : null}
          </span>
        </div>
      </div>
    </div>
  )
})

function HeatmapSectionGrid({
  items,
  accounts,
  now,
  expanded,
  showSlotCode,
  selectedIds,
  onToggleSelect,
  onToggle,
  onOpenDetail,
  onCardKeyDown,
}: {
  items: CardMetrics[]
  accounts?: UsageAccountRow[]
  now: number
  expanded: ReadonlySet<string>
  showSlotCode: boolean
  selectedIds?: ReadonlySet<string>
  onToggleSelect?: (id: string, shiftKey: boolean) => void
  onToggle: (id: string) => void
  onOpenDetail: (vm: Vm) => void
  onCardKeyDown: (e: KeyboardEvent<HTMLButtonElement>, vm: Vm) => void
}) {
  const containerRef = useRef<HTMLDivElement | null>(null)
  const shouldVirtualize = items.length > LIST_VIRTUALIZE_THRESHOLD
  const cols = useResponsiveGridColumns(containerRef, 340, 6, shouldVirtualize)
  const scrollMargin = useElementScrollMargin(containerRef, shouldVirtualize)

  const visualRows = useMemo(() => {
    if (!shouldVirtualize) return [] as CardMetrics[][]
    const rows: CardMetrics[][] = []
    let current: CardMetrics[] = []
    for (const item of items) {
      if (expanded.has(item.vm.id)) {
        if (current.length) {
          rows.push(current)
          current = []
        }
        rows.push([item])
      } else {
        current.push(item)
        if (current.length >= cols) {
          rows.push(current)
          current = []
        }
      }
    }
    if (current.length) rows.push(current)
    return rows
  }, [shouldVirtualize, items, expanded, cols])

  const rowVirtualizer = useWindowVirtualizer({
    enabled: shouldVirtualize,
    count: shouldVirtualize ? visualRows.length : 0,
    estimateSize: (idx) => {
      const row = visualRows[idx]
      return row && row.length === 1 && expanded.has(row[0].vm.id) ? 420 : 126
    },
    gap: 6,
    overscan: 3,
    scrollMargin,
    initialRect: DEFAULT_VIRTUAL_WINDOW_RECT,
  })
  const rowVirtualizerRef = useRef(rowVirtualizer)
  rowVirtualizerRef.current = rowVirtualizer
  useEffect(() => {
    if (shouldVirtualize) {
      rowVirtualizerRef.current.measure()
    }
  }, [shouldVirtualize, cols, expanded])

  const renderCardItem = (m: CardMetrics) => {
    const open = expanded.has(m.vm.id)
    const selected = selectedIds?.has(m.vm.id) ?? false
    const detailId = `vm-heat-detail-${m.vm.id}`
    return (
      <div
        key={m.vm.id}
        role='listitem'
        className={
          open
            ? shouldVirtualize
              ? 'grid gap-y-1.5'
              : 'col-span-full grid grid-cols-subgrid gap-y-1.5'
            : 'min-w-0'
        }
      >
        <HeatCard
          m={m}
          now={now}
          open={open}
          selected={selected}
          showSlotCode={showSlotCode}
          onToggleSelect={onToggleSelect}
          onToggle={onToggle}
          onOpenDetail={onOpenDetail}
          onCardKeyDown={onCardKeyDown}
        />
        {open ? (
          <div className='col-span-full overflow-hidden rounded-[6px] border border-border bg-[color:var(--ops-drawer-bg)]'>
            <VmRowDetail
              id={detailId}
              vm={m.vm}
              accounts={accounts}
              now={now}
              theme='ops'
              onOpenDetail={() => onOpenDetail(m.vm)}
            />
          </div>
        ) : null}
      </div>
    )
  }

  if (!shouldVirtualize) {
    return (
      <div
        ref={containerRef}
        role='list'
        aria-label='槽位热力卡片矩阵'
        className='grid grid-flow-row-dense grid-cols-[repeat(auto-fill,minmax(min(100%,340px),1fr))] gap-1.5'
      >
        {items.map(renderCardItem)}
      </div>
    )
  }

  const virtualRows = rowVirtualizer.getVirtualItems()
  const topPad =
    virtualRows.length > 0
      ? Math.max(0, virtualRows[0].start - scrollMargin)
      : 0
  const bottomPad =
    virtualRows.length > 0
      ? Math.max(
          0,
          rowVirtualizer.getTotalSize() -
            (virtualRows[virtualRows.length - 1].end - scrollMargin)
        )
      : 0

  return (
    <div
      ref={containerRef}
      data-virtualized='true'
      role='list'
      aria-label='槽位热力卡片矩阵'
      className='flex flex-col gap-1.5'
      style={{
        paddingTop: `${topPad}px`,
        paddingBottom: `${bottomPad}px`,
      }}
    >
      {virtualRows.map((vr) => {
        const rowItems = visualRows[vr.index] ?? []
        const isExpandedRow =
          rowItems.length === 1 && expanded.has(rowItems[0].vm.id)
        return (
          <div
            key={vr.key}
            ref={rowVirtualizer.measureElement}
            data-index={vr.index}
            data-virtual-row={vr.index}
            className='grid gap-1.5'
            style={{
              gridTemplateColumns: isExpandedRow
                ? 'minmax(0, 1fr)'
                : `repeat(${cols}, minmax(0, 1fr))`,
            }}
          >
            {rowItems.map(renderCardItem)}
          </div>
        )
      })}
    </div>
  )
}

export function VmHeatmapMatrix({
  vms,
  accounts,
  showSlotCode = true,
  selection,
}: {
  vms: Vm[]
  accounts?: UsageAccountRow[]
  showSlotCode?: boolean
  selection?: VmBatchSelection
}) {
  const actions = useVmActions()
  const now = useNow()
  const [sort, setSort] = useState<{ key: MatrixSortKey; dir: 1 | -1 } | null>(
    null
  )
  const [grouped, setGrouped] = useBoolFlag('kin.vm.heat-group', false)
  const [collapsed, setCollapsed] = useState<ReadonlySet<VmZone>>(
    () => new Set<VmZone>(['unavailable'])
  )
  const [expanded, setExpanded] = useState<ReadonlySet<string>>(() => new Set())

  const toggleGroup = (k: VmZone) =>
    setCollapsed((prev) => {
      const next = new Set(prev)
      if (next.has(k)) next.delete(k)
      else next.add(k)
      return next
    })

  const setOpen = useCallback(
    (id: string, open: boolean) =>
      setExpanded((prev) => {
        if (prev.has(id) === open) return prev
        const next = new Set(prev)
        if (open) next.add(id)
        else next.delete(id)
        return next
      }),
    []
  )

  const toggle = useCallback(
    (id: string) =>
      setExpanded((prev) => {
        const next = new Set(prev)
        if (next.has(id)) next.delete(id)
        else next.add(id)
        return next
      }),
    []
  )

  const onSort = (key: MatrixSortKey) => {
    const first: 1 | -1 = MATRIX_ASC_FIRST.has(key) ? 1 : -1
    setSort((prev) => {
      if (!prev || prev.key !== key) return { key, dir: first }
      if (prev.dir === first) return { key, dir: first === 1 ? -1 : 1 }
      return null
    })
  }

  const cards = useMemo(() => {
    const list = vms.map((vm) => buildCardMetrics(vm, now, accounts))
    if (!sort) return list
    const { key, dir } = sort
    return list
      .map((item, idx) => ({ item, idx }))
      .sort((a, b) => {
        const ua = availabilityStateOf(a.item.vm) === 'unavailable'
        const ub = availabilityStateOf(b.item.vm) === 'unavailable'
        if (ua !== ub) return ua ? 1 : -1
        if (!ua) {
          const ra = isRestrictedSchedule(a.item.vm)
          const rb = isRestrictedSchedule(b.item.vm)
          if (ra !== rb) return ra ? 1 : -1
        }
        if (key === 'name') {
          return (
            dir *
              a.item.displayName.localeCompare(b.item.displayName, 'en', {
                numeric: true,
              }) || a.idx - b.idx
          )
        }
        const val = (m: CardMetrics): number | null => {
          if (key === 'health') return m.health
          if (key === '5h') return m.win['5h']?.pct ?? null
          if (key === '7d') return m.win['7d']?.pct ?? null
          if (key === 'spend') return m.spend
          if (key === 'today') return m.today
          return m.queue
        }
        const x = val(a.item)
        const y = val(b.item)
        if (x == null || y == null) {
          return x == null && y == null ? a.idx - b.idx : x == null ? 1 : -1
        }
        return dir * (x - y) || a.idx - b.idx
      })
      .map((x) => x.item)
  }, [vms, accounts, sort, now])

  const sections = useMemo(() => {
    if (!grouped) {
      return [{ key: 'all' as const, label: '', items: cards, head: false }]
    }
    return ZONES.map((z) => ({
      key: z.key,
      label: z.label,
      items: cards.filter((c) => zoneOf(c.vm) === z.key),
      head: true,
    })).filter((s) => s.items.length > 0)
  }, [cards, grouped])

  const onToggleSelect = selection?.onToggle
  const openDetail = actions.openDetail
  // 只读客户没有详情页：Shift+Enter 不打开详情，提示里也不写。
  const readOnly = isReadOnlyActions(actions)
  const onCardKeyDown = useCallback(
    (e: KeyboardEvent<HTMLButtonElement>, vm: Vm) => {
      if (e.target !== e.currentTarget) return
      if (e.key === 'Enter' && e.shiftKey && !readOnly) {
        e.preventDefault()
        openDetail(vm)
        return
      }
      if (onToggleSelect && e.key === ' ') {
        e.preventDefault()
        onToggleSelect(vm.id, e.shiftKey)
        return
      }
      if (e.key === 'Escape') {
        setOpen(vm.id, false)
        return
      }
      if (
        e.key === 'ArrowLeft' ||
        e.key === 'ArrowRight' ||
        e.key === 'ArrowUp' ||
        e.key === 'ArrowDown'
      ) {
        const container = e.currentTarget.closest('[data-vm-heatmap-matrix]')
        const allCards = [
          ...(container?.querySelectorAll<HTMLElement>(
            '[data-vm-heat-card-trigger]'
          ) ?? []),
        ]
        const i = allCards.indexOf(e.currentTarget)
        if (i < 0) return
        let target: HTMLElement | undefined
        if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
          const curRect = e.currentTarget.getBoundingClientRect()
          const dir = e.key === 'ArrowDown' ? 1 : -1
          const cand = allCards.filter((el) => {
            const r = el.getBoundingClientRect()
            return (
              Math.abs(r.left - curRect.left) <= 16 &&
              (dir > 0 ? r.top > curRect.top + 4 : r.top < curRect.top - 4)
            )
          })
          target = dir > 0 ? cand[0] : cand[cand.length - 1]
        } else {
          const step = e.key === 'ArrowRight' ? 1 : -1
          target = allCards[i + step]
        }
        if (target) {
          e.preventDefault()
          target.focus()
        }
      }
    },
    [openDetail, readOnly, onToggleSelect, setOpen]
  )

  return (
    <div data-vm-heatmap-matrix className='space-y-2'>
      {/* 顶部微工具条：按状态分组 / 全部展开 / 全部收起 */}
      <div className='flex flex-wrap items-center justify-end gap-1.5'>
        <Button
          type='button'
          size='sm'
          variant={grouped ? 'default' : 'outline'}
          aria-pressed={grouped}
          className='h-7 gap-1 px-2 text-xs'
          onClick={() => setGrouped(!grouped)}
        >
          <Layers className='size-3.5' />
          按状态分组
        </Button>
        <Button
          type='button'
          size='sm'
          variant='outline'
          className='h-7 gap-1 px-2 text-xs'
          disabled={cards.length === 0}
          onClick={() => setExpanded(new Set(cards.map((c) => c.vm.id)))}
        >
          <ChevronsUpDown className='size-3.5' />
          全部展开
        </Button>
        <Button
          type='button'
          size='sm'
          variant='outline'
          className='h-7 gap-1 px-2 text-xs'
          disabled={expanded.size === 0}
          onClick={() => setExpanded(new Set())}
        >
          <ChevronsDownUp className='size-3.5' />
          全部收起
        </Button>
      </div>

      {/* 方案 3 专属排序条 + 右侧热力/健康图例 */}
      <div
        data-vm-heat-sortbar
        className='flex min-h-[30px] flex-wrap items-center gap-1.5 rounded-t-[6px] border border-border bg-[color:var(--ops-head-bg)] px-2.5 py-1 text-[11px] sm:px-3 md:sticky md:top-[var(--app-header-height,4rem)] md:z-[6]'
      >
        <span className='mr-0.5 font-semibold text-muted-foreground'>排序</span>
        {MATRIX_SORT_CHIPS.map((chip) => {
          const active = sort?.key === chip.key
          return (
            <button
              key={chip.key}
              type='button'
              data-heat-sort={chip.key}
              aria-pressed={active}
              onClick={() => onSort(chip.key)}
              className={cn(
                'inline-flex items-center gap-0.5 rounded-full border px-2 py-0.5 text-[11px] transition-colors',
                active
                  ? 'border-foreground bg-foreground font-semibold text-background'
                  : 'border-border bg-transparent text-muted-foreground hover:bg-muted hover:text-foreground'
              )}
            >
              <span>{chip.label}</span>
              {active ? (
                sort.dir > 0 ? (
                  <ArrowUp className='size-2.5' />
                ) : (
                  <ArrowDown className='size-2.5' />
                )
              ) : null}
            </button>
          )
        })}
        <div className='ml-auto hidden flex-wrap items-center gap-3 text-[11px] text-muted-foreground lg:flex'>
          {(
            [
              ['h-[7px]', SLOT_BG.ok, '错误率 ≤5%'],
              ['h-[10px]', SLOT_BG.slow, '5–30%'],
              ['h-[13px]', SLOT_BG.down, '>30%'],
              ['h-[2px]', SLOT_BG.none, '无请求'],
            ] as const
          ).map(([h, bg, label]) => (
            <span key={label} className='inline-flex items-end gap-1'>
              <i
                className={cn('inline-block w-1.5', h)}
                style={{ backgroundColor: bg }}
              />
              {label}
            </span>
          ))}
          <span className='inline-flex items-center gap-1'>
            <i className='vm-heat-legend-bar' aria-hidden='true' />
            额度用量 低 → 满
          </span>
        </div>
      </div>

      {/* 矩阵主体 */}
      <div className='space-y-2'>
        {sections.map((sec) => {
          const isCol = sec.head && collapsed.has(sec.key as VmZone)
          const secReq = sec.items.reduce((n, x) => n + x.hReq, 0)
          const secOk = sec.items.reduce((n, x) => n + x.hOk, 0)
          const secSpend = sumVmLifetimeUsage(
            sec.items.map((item) => item.vm),
            accounts
          ).cost
          const secPct = secReq ? (secOk / secReq) * 100 : null
          return (
            <div key={sec.key} className='space-y-1.5'>
              {sec.head ? (
                <div className='flex flex-wrap items-center gap-x-3 gap-y-1 rounded-[5px] border border-border bg-[color:var(--ops-group-bg)] px-2.5 py-1 text-[11.5px] text-muted-foreground sm:gap-4'>
                  <button
                    type='button'
                    aria-expanded={!isCol}
                    onClick={() => toggleGroup(sec.key as VmZone)}
                    className='inline-flex items-center gap-1.5 font-semibold text-foreground'
                  >
                    <ChevronRight
                      className={cn(
                        'size-3 transition-transform motion-reduce:transition-none',
                        !isCol && 'rotate-90'
                      )}
                    />
                    <span>{sec.label}</span>
                    <span className='font-mono font-normal text-muted-foreground'>
                      {sec.items.length} 台
                    </span>
                  </button>
                  <span>
                    成功率{' '}
                    <b className='font-mono text-foreground'>
                      {fmtHealthPct(secPct)}
                    </b>
                  </span>
                  <span>
                    24h 请求{' '}
                    <b className='font-mono text-foreground'>
                      {fmtNum(secReq)}
                    </b>
                  </span>
                  <span>
                    全周期总消耗{' '}
                    <b className='font-mono text-foreground'>
                      {secSpend ? fmtUsd(secSpend, 2) : '—'}
                    </b>
                  </span>
                  {isCol ? (
                    <span className='ml-auto text-[color:var(--text-tertiary)]'>
                      已折叠
                    </span>
                  ) : null}
                  {selection?.onToggleMany
                    ? (() => {
                        const secIds = sec.items.map((x) => x.vm.id)
                        const secAll =
                          secIds.length > 0 &&
                          secIds.every((id) => selection.selectedIds.has(id))
                        return (
                          <button
                            type='button'
                            className='rounded px-1.5 py-0.5 text-[11px] font-medium text-primary hover:bg-primary/10'
                            onClick={() =>
                              selection.onToggleMany?.(secIds, !secAll)
                            }
                          >
                            {secAll ? '取消本组' : '全选本组'}
                          </button>
                        )
                      })()
                    : null}
                </div>
              ) : null}

              {isCol ? null : (
                <HeatmapSectionGrid
                  items={sec.items}
                  accounts={accounts}
                  now={now}
                  expanded={expanded}
                  showSlotCode={showSlotCode}
                  selectedIds={selection?.selectedIds}
                  onToggleSelect={onToggleSelect}
                  onToggle={toggle}
                  onOpenDetail={openDetail}
                  onCardKeyDown={onCardKeyDown}
                />
              )}
            </div>
          )
        })}
      </div>

      {/* 底部操作提示 */}
      <p className='px-1 text-[11.5px] text-[color:var(--text-tertiary)]'>
        热力卡片矩阵：每台一张微卡，24h
        健康条加额度热块（底色越深用得越多），受限和不可调度换描边。
        <span className='ml-2 hidden sm:inline'>
          <kbd className='rounded border border-border bg-card px-1 font-mono text-[10.5px]'>
            Enter
          </kbd>{' '}
          展开 / 收起，
          {readOnly ? null : (
            <>
              <kbd className='rounded border border-border bg-card px-1 font-mono text-[10.5px]'>
                Shift
              </kbd>
              +
              <kbd className='rounded border border-border bg-card px-1 font-mono text-[10.5px]'>
                Enter
              </kbd>{' '}
              详情页，
            </>
          )}
          <kbd className='rounded border border-border bg-card px-1 font-mono text-[10.5px]'>
            Esc
          </kbd>{' '}
          收起，方向键在卡片间移动。
        </span>
      </p>
    </div>
  )
}
