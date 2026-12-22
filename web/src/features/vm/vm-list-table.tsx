import {
  memo,
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  type KeyboardEvent,
  type MouseEvent,
  type PointerEvent as ReactPointerEvent,
  type ReactNode,
} from 'react'
import { useQueryClient } from '@tanstack/react-query'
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
  Eye,
  Layers,
  CircleCheck,
  CircleOff,
  ExternalLink,
  RotateCcw,
  TriangleAlert,
  Zap,
} from 'lucide-react'
import { credentialRegistrationOf } from '@/lib/cred-type'
import { fmtResetClock, resetCountdown } from '@/lib/fable-status'
import { fmtAgo, fmtExpiresAt, fmtNum, fmtUsd } from '@/lib/format'
import {
  geminiAccountStatus,
  geminiBusinessEvidenceValid,
  geminiEligibilityNotice,
  geminiEvidenceDetail,
  geminiGoogleAccountBadge,
  geminiInferenceErrorAction,
  geminiInferenceErrorLabel,
  geminiModelAvailability,
  geminiQuotaLabel,
} from '@/lib/gemini-account-status'
import { geminiPlanLabel } from '@/lib/gemini-plan'
import { resolveSubscriptionExpiry } from '@/lib/subscription-expiry'
import { tierVisual } from '@/lib/tier-visual'
import { cn } from '@/lib/utils'
import {
  fmtHealthPct,
  HEALTH_FG,
  healthSummary,
  healthTone,
  SLOT_BG,
} from '@/lib/vm-health'
import {
  isCodexVm,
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
  warmupPhaseLabel,
} from '@/lib/vm-status'
import {
  sumVmLifetimeUsage,
  vmCostLedger,
  vmLifetimeCostTooltip,
  vmTodayStats,
  vmWeekOutcome,
} from '@/lib/vm-usage'
import { useBoolFlag } from '@/hooks/use-bool-flag'
import { useIsMobile } from '@/hooks/use-mobile'
import { useNow } from '@/hooks/use-now'
import {
  DEFAULT_VIRTUAL_WINDOW_RECT,
  LIST_VIRTUALIZE_THRESHOLD,
  useElementScrollMargin,
  useWindowVirtualizer,
} from '@/hooks/use-virtualizer'
import { Button } from '@/components/ui/button'
import { Checkbox } from '@/components/ui/checkbox'
import { GeminiMockBadge, SupplierBadge } from '@/features/afo/supplier-badge'
import { meQueryOptions } from '@/features/auth/queries'
import type { GeminiComputerGeo } from '@/features/import/gemini-environments'
import {
  classifyGeoSource,
  formatGeminiGeoLocation,
} from '@/features/import/gemini-identity-section'
import { NodePoolBadges } from '@/features/pools/node-pool-badges'
import { ProxyChip } from '@/features/proxies/proxy-chip'
import { AutoStopBadge } from '@/features/vm/auto-stop-badge'
import {
  GeminiCreditsBadge,
  GeminiFamilyMiniStrip,
} from '@/features/vm/gemini-account-quota'
import { HealthScopePills } from '@/features/vm/health-status-badges'
import { OpenAiDegradationBadge } from '@/features/vm/openai-degradation-badge'
import {
  SchedulableSwitch,
  vmSchedulableProps,
} from '@/features/vm/schedulable-switch'
import { SubscriptionExpiryBadge } from '@/features/vm/subscription-expiry-badge'
import { riskFg, RISK_SOLID, riskLevel } from '@/features/vm/usage-meter'
import { PlatformMark, SlotCodeBadge } from '@/features/vm/vm-account-identity'
import { VmActionMenu } from '@/features/vm/vm-action-menu'
import { useVmActions } from '@/features/vm/vm-actions-context'
import type { VmBatchSelection } from '@/features/vm/vm-batch-selection'
import {
  compactGeminiPlanBadge,
  HeatQuotaTile,
  SLOT_HEIGHT,
} from '@/features/vm/vm-heatmap-matrix'
import type { VmPageTheme } from '@/features/vm/vm-page-theme'
import { useVmPerms } from '@/features/vm/vm-perms'
import {
  emptyZoneCounts,
  vmWindows,
  type WindowKey,
  type WindowReadout,
  ZONES,
  zoneOf,
  type VmZone,
} from '@/features/vm/vm-rack-model'
import { VmRowDetail } from '@/features/vm/vm-row-detail'
import { schedulingPriorityTextClass } from '@/features/vm/vm-type-visual'
import { windowTiming } from '@/features/vm/window-timing'
import type { VmTableSort } from './list-view-state'
import { VmColumnSettings } from './vm-column-settings'
import {
  DEFAULT_COL_ORDER,
  isDefaultColOrder,
  moveCol,
  readColOrder,
  readHiddenCols,
  scopedColStorage,
  writeColOrder,
  writeHiddenCols,
} from './vm-table-columns'

/** 行内点到这些元素时不切换展开。 */
const ROW_INTERACTIVE =
  'button, a, input, select, textarea, label, [role="switch"], [role="checkbox"], [role="menuitem"], [role="separator"], [data-row-stop]'

export const FIRST_COL_STORAGE_KEY = 'kin.vm.first-col-width'
export const FIRST_COL_MIN_WIDTH = 200
export const FIRST_COL_MAX_WIDTH = 960
export const FIRST_COL_STEP = 16
export const FIRST_COL_DEFAULT_MIN = 240
export const FIRST_COL_MOBILE_WIDTH = 156

const SELECTION_COL_WIDTH = 34

/**
 * 可移动列的调宽契约：
 * `DATA_COL_KEYS` 保留尾部「轨道顺序 ↔ 存储键」映射，宽度按列 id（非轨道
 * 下标）存储，勾选形态在模板头部多插的 34px 不影响数据列键位；与首列的
 * `kin.vm.first-col-width` 互不读写对方存储。
 */
export const DATA_COL_WIDTHS_STORAGE_KEY = 'kin.vm.col-widths'
export const DATA_COL_MIN_WIDTH = 28
export const DATA_COL_MAX_WIDTH = 960
export const DATA_COL_STEP = 8
/** 顺序即轨道顺序：今日请求数/会话占位在途/排队/请求中/全周期总消耗/Token/$每请求/操作。 */
export const DATA_COL_KEYS: readonly string[] = [
  'today',
  'seats',
  'queue',
  'inflight',
  'spend',
  'tokens',
  'perReq',
  '__ops__',
]
/** 与 DATA_COL_KEYS 逐位对应的默认轨道宽；按内容定宽（minmax(min,auto)），拖拽后切固定像素宽。 */
export const DATA_COL_DEFAULTS: readonly string[] = [
  'minmax(76px,auto)',
  'minmax(80px,auto)',
  'minmax(40px,auto)',
  'minmax(40px,auto)',
  'minmax(80px,auto)',
  'minmax(60px,auto)',
  'minmax(62px,auto)',
  '56px',
]

// 保留旧尾部键的序列化相对顺序，新增可调列追加到白名单。
const RESIZABLE_COL_KEYS = [
  ...DATA_COL_KEYS,
  ...DEFAULT_COL_ORDER.filter((id) => !DATA_COL_KEYS.includes(id)),
]

function trackMinPx(track: string): number {
  return Number(/(\d+)px/.exec(track)?.[1] ?? 0)
}

export function clampDataColWidth(width: number): number {
  if (!Number.isFinite(width)) {
    return trackMinPx(DATA_COL_DEFAULTS[0]) || 76
  }
  return Math.min(
    DATA_COL_MAX_WIDTH,
    Math.max(DATA_COL_MIN_WIDTH, Math.round(width))
  )
}

export function readDataColWidths(
  storage: Pick<Storage, 'getItem'> | undefined = typeof localStorage !==
  'undefined'
    ? localStorage
    : undefined
): Record<string, number> {
  if (!storage) return {}
  try {
    const raw = storage.getItem(DATA_COL_WIDTHS_STORAGE_KEY)
    if (!raw) return {}
    const parsed = JSON.parse(raw)
    if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) {
      return {}
    }
    const out: Record<string, number> = {}
    for (const [key, value] of Object.entries(parsed)) {
      const num = Number(value)
      if (RESIZABLE_COL_KEYS.includes(key) && Number.isFinite(num) && num > 0) {
        out[key] = clampDataColWidth(num)
      }
    }
    return out
  } catch {
    return {}
  }
}

export function writeDataColWidths(
  widths: Record<string, number>,
  storage:
    | Pick<Storage, 'setItem' | 'removeItem'>
    | undefined = typeof localStorage !== 'undefined' ? localStorage : undefined
): void {
  if (!storage) return
  try {
    const hasAny = Object.keys(widths).length > 0
    if (hasAny) {
      storage.setItem(
        DATA_COL_WIDTHS_STORAGE_KEY,
        JSON.stringify(widths, RESIZABLE_COL_KEYS)
      )
    } else {
      storage.removeItem(DATA_COL_WIDTHS_STORAGE_KEY)
    }
  } catch {
    /* 隐私模式下写不进去，仅在当前会话内生效 */
  }
}

function nextColWidthForKey(
  key: string,
  currentWidth: number | null,
  fallbackWidth: number,
  step: number,
  clamp: (w: number) => number
): { handled: boolean; next: number | null } {
  if (key === 'Home') return { handled: true, next: null }
  if (key === 'ArrowLeft' || key === 'ArrowRight') {
    const base = currentWidth ?? fallbackWidth
    const delta = key === 'ArrowRight' ? step : -step
    return { handled: true, next: clamp(base + delta) }
  }
  return { handled: false, next: currentWidth }
}

export function nextDataColWidthForKey(
  key: string,
  currentWidth: number | null,
  fallbackWidth: number
): { handled: boolean; next: number | null } {
  return nextColWidthForKey(
    key,
    currentWidth,
    fallbackWidth,
    DATA_COL_STEP,
    clampDataColWidth
  )
}

export function clampFirstColWidth(width: number): number {
  if (!Number.isFinite(width)) return FIRST_COL_DEFAULT_MIN
  return Math.min(
    FIRST_COL_MAX_WIDTH,
    Math.max(FIRST_COL_MIN_WIDTH, Math.round(width))
  )
}

export function readFirstColWidth(
  storage: Pick<Storage, 'getItem'> | undefined = typeof localStorage !==
  'undefined'
    ? localStorage
    : undefined
): number | null {
  if (!storage) return null
  try {
    const raw = storage.getItem(FIRST_COL_STORAGE_KEY)
    if (raw == null || raw === '') return null
    const parsed = Number(raw)
    if (
      !Number.isInteger(parsed) ||
      parsed < FIRST_COL_MIN_WIDTH ||
      parsed > FIRST_COL_MAX_WIDTH
    ) {
      return null
    }
    return parsed
  } catch {
    return null
  }
}

export function writeFirstColWidth(
  width: number | null,
  storage:
    | Pick<Storage, 'setItem' | 'removeItem'>
    | undefined = typeof localStorage !== 'undefined' ? localStorage : undefined
): void {
  if (!storage) return
  try {
    if (width == null) {
      storage.removeItem(FIRST_COL_STORAGE_KEY)
    } else {
      storage.setItem(FIRST_COL_STORAGE_KEY, String(clampFirstColWidth(width)))
    }
  } catch {
    /* 隐私模式下写不进去，仅在当前会话内生效 */
  }
}

export function nextFirstColWidthForKey(
  key: string,
  currentWidth: number | null,
  measuredWidth = FIRST_COL_DEFAULT_MIN
): { handled: boolean; next: number | null } {
  return nextColWidthForKey(
    key,
    currentWidth,
    measuredWidth,
    FIRST_COL_STEP,
    clampFirstColWidth
  )
}

/**
 * 共享网格轨道：默认首列 `minmax(240px,max-content)` 完整展示信息，
 * 用户拖拽/键盘微调后切为固定像素宽；通过 subgrid 保证表头与所有行严格对齐。
 *
 * - 「次要信息常显」时（`accountCol = true`），账号和出口单独成列，不再挤在槽位格里。
 * - 除槽位与用户手动拖拽定宽的列外，其余列按内容定宽（`minmax(min,auto)`），表头不叠字、数据不截断，
 *   屏幕更宽时多余宽度平均分给未固定的列，不再全堆给 5H / 7D / Fable。
 * - 第 3 参 `colWidths` 兼容原尾部列宽，第 5 参 `order` 同时决定表头、行和轨道顺序。
 */
const COL_TRACK_DEFAULTS: Readonly<Record<string, string>> = {
  account: 'minmax(96px,auto)',
  exit: 'minmax(96px,auto)',
  sched: 'minmax(170px,auto)',
  health: 'minmax(190px,auto)',
  '5h': 'minmax(104px,auto)',
  '7d': 'minmax(104px,auto)',
  fable: 'minmax(104px,auto)',
  ...Object.fromEntries(
    DATA_COL_KEYS.map((key, i) => [key, DATA_COL_DEFAULTS[i]])
  ),
}

function visibleColOrder(order: readonly string[], accountCol: boolean) {
  return order.filter((id) => accountCol || (id !== 'account' && id !== 'exit'))
}

function colTrack(id: string, colWidths: Readonly<Record<string, number>>) {
  const width = colWidths[id]
  return width != null
    ? `${clampDataColWidth(width)}px`
    : COL_TRACK_DEFAULTS[id]
}

export function buildVmTableGridTemplate(
  selection: boolean,
  firstColWidth: number | null,
  colWidths: Readonly<Record<string, number>> = {},
  accountCol = false,
  order: readonly string[] = DEFAULT_COL_ORDER,
  mobile = false,
  coarse = false
): string {
  const firstTrack = mobile
    ? `${FIRST_COL_MOBILE_WIDTH}px`
    : firstColWidth == null
      ? `minmax(${FIRST_COL_DEFAULT_MIN}px,max-content)`
      : `${clampFirstColWidth(firstColWidth)}px`
  const pre = coarse ? '44px' : '34px'
  const trail = coarse ? '96px' : '56px'
  const prefix = selection ? `${pre} ${pre}` : pre
  const tracks = visibleColOrder(order, accountCol).map((id) =>
    colTrack(id, colWidths)
  )
  return `${prefix} ${firstTrack} ${tracks.join(' ')} ${trail}`
}

export function buildVmTableMinWidth(
  selection: boolean,
  firstColWidth: number | null,
  colWidths: Readonly<Record<string, number>> = {},
  accountCol = false,
  order: readonly string[] = DEFAULT_COL_ORDER,
  mobile = false
): number {
  const firstMin = mobile
    ? FIRST_COL_MOBILE_WIDTH
    : firstColWidth == null
      ? FIRST_COL_DEFAULT_MIN
      : clampFirstColWidth(firstColWidth)
  const columnsMin = visibleColOrder(order, accountCol).reduce(
    (sum, id) => sum + trackMinPx(colTrack(id, colWidths)),
    0
  )
  return 34 + (selection ? SELECTION_COL_WIDTH : 0) + firstMin + columnsMin + 56
}

export function formatGeminiGeoChip(
  geo?: GeminiComputerGeo | null
): string | null {
  if (!geo) return null
  const iso = String(geo.iso3166 || '')
    .trim()
    .toUpperCase()
  const country = String(geo.country || '').trim()
  const regionCode = String(geo.region_code || '')
    .trim()
    .toUpperCase()
  const region = String(geo.region || '').trim()
  const city = String(geo.city || '').trim()
  const head = iso || country
  if (head && regionCode && regionCode !== head) {
    return `${head}·${regionCode}`
  }
  if (head && region && region.toLowerCase() !== head.toLowerCase()) {
    return `${head}·${region}`
  }
  if (head && city && city.toLowerCase() !== head.toLowerCase()) {
    return `${head}·${city}`
  }
  return head || regionCode || region || city || null
}

/** 悬停才出现的次要信息；触屏（pointer-coarse）常显以免操作入口不可达。 */
const SEC =
  'group-data-[pin=true]/tbl:opacity-100 opacity-0 transition-opacity duration-150 group-hover:opacity-100 group-focus-within:opacity-100 group-aria-expanded:opacity-100 pointer-coarse:opacity-100 motion-reduce:transition-none'

const NUM = 'justify-end font-mono tabular-nums'
const TERT = 'text-[color:var(--text-tertiary)]'

const STATE_STYLE: Record<
  ScheduleStateLabel,
  { cls: string; icon: typeof CircleCheck }
> = {
  可用: { cls: 'text-muted-foreground font-medium', icon: CircleCheck },
  不可用: { cls: 'text-[color:var(--status-bad)]', icon: Ban },
}

const STATE_ICON_FG: Partial<Record<ScheduleStateLabel, string>> = {
  可用: 'text-[color:var(--status-ok)]',
}

function geminiSchedSummary(vm: Vm): {
  text: string | null
  title: string
  warn: boolean
} | null {
  const environment = vm.gemini
  if (!environment) return null
  const status = geminiAccountStatus(environment, vm.unschedulable_text)
  const { authorization, blocker, inference, lastInference, modelsLabel } =
    status
  const notice = geminiEligibilityNotice(environment.account, lastInference)
  const failed =
    lastInference?.state === 'failed'
      ? geminiInferenceErrorLabel(
          lastInference.error_code,
          lastInference.upstream_reason
        )
      : null
  const failureAction =
    lastInference?.state === 'failed'
      ? geminiInferenceErrorAction(
          lastInference.error_code,
          lastInference.upstream_reason
        )
      : null
  const business = geminiBusinessEvidenceValid(environment)
    ? environment.last_business_success
    : null
  const at =
    business?.finished_at ??
    lastInference?.finished_at ??
    lastInference?.started_at
  const age = at ? fmtAgo(at) || at : ''
  const run = business
    ? ['业务', business.model, age].filter(Boolean).join(' · ')
    : lastInference
      ? [lastInference.model, age].filter(Boolean).join(' · ')
      : null
  const warnText = notice?.label ?? failed
  const aside = blocker ? authorization.text : modelsLabel
  const title = [
    status.tone.text,
    authorization.text,
    status.accountCheck,
    modelsLabel,
    blocker ??
      (environment.auth_state === 'authorized' ? '候选条件已满足' : null),
    environment.schedulable === false ? '已手动关闭调度' : null,
    environment.restriction?.text
      ? `当前受限：${environment.restriction.text}`
      : null,
    notice ? `${notice.label}：${notice.action}` : null,
    [inference.text, run, failed].filter(Boolean).join(' · '),
    failureAction,
    geminiEvidenceDetail(environment),
    geminiQuotaLabel(environment),
    environment.quota_status?.exhausted_models.join('、'),
    environment.quota_status?.checked_at
      ? `额度更新时间：${environment.quota_status.checked_at}`
      : null,
    environment.quota_status?.reset_at
      ? `最早已知额度恢复时间：${environment.quota_status.reset_at}`
      : null,
    '授权状态、模型列表与真实对话属于不同阶段校验；配额按账号已启用模型汇总，API Key 速率限制另计',
    '5H / 7D 优先展示 Google 官方共享配额窗口已用比例，缺失时按模型配额推算',
  ]
    .filter(Boolean)
    .join('\n')
  const text =
    vm.restriction_text ||
    blocker ||
    geminiQuotaLabel(environment) ||
    (environment.auth_state === 'disabled'
      ? '已停用'
      : environment.schedulable === false
        ? '手动关闭'
        : warnText || run || aside)
  return {
    text,
    title,
    warn: Boolean(warnText && text === warnText),
  }
}

function extractDetailText(val: unknown): string {
  if (typeof val === 'string') return val.trim()
  if (val && typeof val === 'object') {
    const rec = val as Record<string, unknown>
    for (const k of ['message', 'detail', 'reason', 'error', 'summary']) {
      if (typeof rec[k] === 'string' && rec[k].trim()) {
        return rec[k].trim()
      }
    }
  }
  return ''
}

function unavailableReasonDetail(
  vm: Vm,
  baseText: string | null
): string | null {
  const cleanBase = baseText?.trim() || ''
  const finding = vm.health_verdict?.findings?.[0]
  const rawCandidates = [
    extractDetailText(vm.unschedulable_detail),
    vm.gemini?.disabled_reason,
    vm.gemini?.last_error,
    vm.gemini?.account?.error_message,
    vm.gemini?.last_inference?.error_detail,
    finding?.message,
    vm.refresh_error,
    vm.last_probe?.error,
  ]
  const detail =
    rawCandidates
      .map((s) => (typeof s === 'string' ? s.trim() : ''))
      .find(
        (s) =>
          s.length > 0 &&
          s !== '不可用' &&
          s !== '账号不可用' &&
          s.toLowerCase() !== 'unavailable'
      ) || ''
  if (!cleanBase || cleanBase === '不可用' || cleanBase === '账号不可用') {
    return detail || cleanBase || null
  }
  if (!detail || detail === cleanBase || cleanBase.includes(detail)) {
    return cleanBase
  }
  if (detail.includes(cleanBase)) return detail
  return `${cleanBase} · ${detail}`
}

function SchedCell({ vm, now }: { vm: Vm; now: number }) {
  const actions = useVmActions()
  const perms = useVmPerms(actions.perms)
  const level = Number(vm.schedule_level)
  const levelOk = Number.isInteger(level) && level >= 1 && level <= 10
  const manual = vm.schedule_level_mode === 'manual'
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
  const geminiSummary = geminiSchedSummary(vm)
  const googleBadge = vm.gemini ? geminiGoogleAccountBadge(vm.gemini) : null
  const baseUnavailable = manuallyOff
    ? '手动关闭'
    : vm.unschedulable_text || tone.text
  const reason = geminiSummary
    ? restricted && restrictLabel
      ? `受限 · ${restrictLabel}`
      : label === '不可用'
        ? unavailableReasonDetail(vm, geminiSummary.text)
        : geminiSummary.text
    : restricted
      ? `受限 · ${restrictLabel || tone.text}`
      : label === '不可用'
        ? unavailableReasonDetail(vm, baseUnavailable)
        : null
  const alwaysShowReason = label === '不可用'
  const reasonTitle =
    [reason, geminiSummary?.title].filter(Boolean).join('\n') || undefined
  return (
    <>
      {/* 模型降级状态放在调度列最前，手机和桌面不横滚可见；平板（md–lg，侧栏展开）改在首列显示。非 Codex 槽位返回 null。 */}
      <span
        data-degradation-in='sched'
        className='contents md:max-lg:hidden max-sm:[&_[data-count-prefix]]:hidden'
      >
        <OpenAiDegradationBadge vm={vm} compact />
      </span>
      <SchedulableSwitch {...vmSchedulableProps(vm)} />
      <span
        className={cn(
          'inline-flex w-[64px] shrink-0 items-center gap-1 font-semibold',
          label === '不可用' && manuallyOff
            ? TERT
            : breaker
              ? 'text-[color:var(--status-caution)]'
              : restricted
                ? 'text-[color:var(--status-warn)]'
                : style.cls
        )}
        title={reasonTitle}
      >
        <Icon
          className={cn(
            'size-3 shrink-0',
            !restricted && !manuallyOff && STATE_ICON_FG[label]
          )}
          aria-hidden
        />
        {label}
      </span>
      {googleBadge ? (
        <span
          data-google-account-badge={googleBadge.kind}
          className={cn(
            'inline-flex shrink-0 items-center gap-1 rounded-[4px] border px-1.5 py-px text-[10.5px] leading-[1.4] font-semibold',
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
              data-row-stop=''
              onClick={(e) => e.stopPropagation()}
              className='inline-flex items-center gap-0.5 underline underline-offset-2 hover:opacity-80'
            >
              {googleBadge.urlLabel}
              <ExternalLink className='size-3 shrink-0' aria-hidden />
            </a>
          ) : null}
        </span>
      ) : null}
      <span
        className={cn(
          'w-[42px] shrink-0 rounded-[3px] px-1 text-center text-[11px] leading-[1.5] font-bold tabular-nums',
          levelOk
            ? cn(
                schedulingPriorityTextClass(level),
                manual ? 'shadow-[inset_0_0_0_1px_currentColor]' : 'bg-muted'
              )
            : TERT
        )}
        title={
          levelOk
            ? `${manual ? '手动（manual）' : '自动（auto）'} · 有效值 ${level}（1–10，数字越大越优先）`
            : '没有调度优先级'
        }
      >
        P{levelOk ? level : '—'}
        {levelOk ? (
          <small className='ml-0.5 font-sans font-semibold'>
            {manual ? '手' : '自'}
          </small>
        ) : null}
      </span>
      {reason ? (
        <span
          data-secondary-status=''
          className={cn(
            alwaysShowReason
              ? 'max-w-[240px] min-w-0 flex-1 truncate font-medium'
              : 'max-w-[180px] min-w-0 flex-1 truncate',
            !alwaysShowReason && SEC,
            label === '不可用' && manuallyOff
              ? TERT
              : restricted
                ? breaker
                  ? 'text-[color:var(--status-caution)]'
                  : 'text-[color:var(--status-warn)]'
                : geminiSummary?.warn
                  ? 'text-[color:var(--status-caution)]'
                  : label === '可用' && geminiSummary
                    ? 'text-muted-foreground'
                    : style.cls
          )}
          title={reasonTitle}
        >
          {reason}
        </span>
      ) : null}
      <HealthScopePills
        vm={vm}
        now={now}
        compact
        canRecover={Boolean(perms.power || perms.admin)}
        canUnban={Boolean(perms.admin)}
      />
      {vm.auto_stop?.state === 'pending' ||
      vm.auto_stop?.state === 'completed' ? (
        <AutoStopBadge
          vmId={vm.id}
          isGemini={Boolean(vm.gemini)}
          autoStop={vm.auto_stop}
          canCancel={Boolean(perms.power || perms.admin)}
          compact
        />
      ) : null}
    </>
  )
}

function HealthCell({ vm }: { vm: Vm }) {
  if (vm.gemini && !vm.gemini.billing_ready && !vm.health_24h) {
    return <span className={TERT}>—</span>
  }
  const h = healthSummary(vm.health_24h)
  return (
    <>
      <span
        role='img'
        aria-label='近 24 小时 48 格请求健康时间线'
        className='inline-grid h-4 shrink-0 auto-cols-[2px] grid-flow-col items-end gap-0 min-[1800px]:gap-px'
      >
        {h.slots.map((s, i) => (
          <i
            key={i}
            className='block'
            style={{ height: SLOT_HEIGHT[s], backgroundColor: SLOT_BG[s] }}
          />
        ))}
      </span>
      {h.req ? (
        <>
          <b
            className={cn(
              'font-mono font-bold tabular-nums',
              HEALTH_FG[h.tone]
            )}
            title='近 24h 成功请求 ÷ 总请求'
          >
            {fmtHealthPct(h.pct)}
          </b>
          <span
            className={cn(
              'hidden font-mono text-muted-foreground tabular-nums min-[1800px]:inline',
              SEC
            )}
            title={`成功 ${fmtNum(h.ok)} / 总数 ${fmtNum(h.req)}`}
          >
            {`${h.ok}/${h.req}`}
          </span>
        </>
      ) : (
        <span className={TERT}>24h 无请求</span>
      )}
    </>
  )
}

function QuotaCell({
  vm,
  windowKey,
  w,
  now,
  theme = 'default',
}: {
  vm: Vm
  windowKey: WindowKey
  w: WindowReadout | undefined
  now: number
  theme?: VmPageTheme
}) {
  if (w && w.key !== windowKey) {
    return <HeatQuotaTile vm={vm} windowKey={w.key} w={w} now={now} compact />
  }
  if (theme === 'ops') {
    return (
      <HeatQuotaTile
        vm={vm}
        windowKey={windowKey}
        w={w}
        now={now}
        showLabel={false}
        compact
      />
    )
  }
  if (!w) {
    if (vm.gemini?.auth_method === 'api_key') {
      return (
        <span className={TERT} title='API Key 按量计费，无订阅额度窗口'>
          按量
        </span>
      )
    }
    return (
      <span className={TERT} title='这个档位没有这项额度'>
        —
      </span>
    )
  }
  if (w.note)
    return (
      <span className='truncate text-[color:var(--status-warn)]' title={w.note}>
        {w.note}
      </span>
    )
  if (w.pct == null)
    return (
      <div className='grid w-full grid-cols-[auto_1fr] gap-y-1 font-mono'>
        <span className={TERT}>—</span>
        <span className={cn('text-right text-[11px]', TERT)}>未探测</span>
        <span
          className='col-span-2 h-1 rounded-full bg-[repeating-linear-gradient(135deg,var(--muted)_0_3px,transparent_3px_6px)]'
          aria-hidden
        />
      </div>
    )
  const t = windowTiming(w, now)
  const full = w.pct >= 100
  const hot = w.pct >= 90
  const left = vm.has_token ? resetCountdown(w.reset, now) : null
  const eta = full ? (left ? `${left}恢复` : '已满') : left || '未开窗'
  return (
    <div
      className='grid w-full grid-cols-[auto_1fr] items-baseline gap-y-1 font-mono tabular-nums'
      title={`${w.label} 用量 ${w.pct.toFixed(0)}%${
        t.elapsedPct != null
          ? ` · 时间已过 ${t.elapsedPct.toFixed(0)}% · ${fmtResetClock(w.reset)} 重置`
          : ''
      }`}
    >
      <span
        className={cn(
          w.pct >= 70 ? riskFg(w.pct) : 'text-foreground',
          hot ? 'font-extrabold' : 'font-medium'
        )}
      >
        {w.pct.toFixed(0)}%
      </span>
      <span
        className={cn(
          'text-right text-[11px] whitespace-nowrap',
          full
            ? 'font-semibold text-[color:var(--status-bad)]'
            : cn('text-muted-foreground', !hot && SEC)
        )}
      >
        {eta}
      </span>
      <span className='relative col-span-2 h-1 rounded-full bg-muted'>
        <i
          className='absolute inset-y-0 left-0 rounded-full'
          style={{
            width: `${Math.min(100, w.pct)}%`,
            backgroundColor: RISK_SOLID[riskLevel(w.pct)],
          }}
        />
        {/* 时间进度只放 title 提示，不在轨道上画刻线——
            进度条内任何竖线（无论形态/透明度）都会被读成「用量游标」，
            降透明刻线两轮实测仍稳定被误读。 */}
      </span>
    </div>
  )
}

/** 一行需要的数字，排序与渲染共用。 */
type RowData = {
  vm: Vm
  health: number | null
  hOk: number
  hReq: number
  win: Partial<Record<WindowKey, WindowReadout>>
  custom: WindowReadout[]
  today: number
  hasSeats: boolean
  seatsUsed: number | null
  seatsMax: number | null
  queue: number | null
  inflight: number | null
  spend: number
  tokens: number
  perReq: number | null
}

function rowData(vm: Vm, accounts?: UsageAccountRow[], now = 0): RowData {
  const [, d7, total] = vmCostLedger(vm, accounts)
  const week = vmWeekOutcome(vm, accounts)
  const win: RowData['win'] = {}
  const windows = vmWindows(vm, now)
  for (const w of windows) win[w.key] = w
  const h = healthSummary(vm.health_24h)
  const occ = vmSessionOccupancy(vm)
  return {
    vm,
    health: h.pct,
    hOk: h.ok,
    hReq: h.req,
    win,
    custom: windows.filter((w) => !['5h', '7d', 'fable'].includes(w.key)),
    today: vmTodayStats(vm, accounts).req,
    hasSeats: occ !== null,
    seatsUsed: occ ? occ.used : null,
    seatsMax: occ ? occ.max : null,
    queue:
      vm.gemini && vm.queue_depth == null ? null : Number(vm.queue_depth) || 0,
    inflight: vm.gemini && vm.inflight == null ? null : vmRequestingCount(vm),
    spend: total.cost,
    tokens: d7.tokens,
    perReq: week.req > 0 && d7.cost ? d7.cost / week.req : null,
  }
}

type SortKey =
  | 'health'
  | '5h'
  | '7d'
  | 'fable'
  | 'today'
  | 'seats'
  | 'queue'
  | 'inflight'
  | 'spend'
  | 'tokens'
  | 'perReq'

const SORT_VALUE: Record<SortKey, (r: RowData) => number | null> = {
  health: (r) => r.health,
  '5h': (r) => r.win['5h']?.pct ?? null,
  '7d': (r) => r.win['7d']?.pct ?? null,
  fable: (r) => r.win.fable?.pct ?? null,
  today: (r) => r.today,
  seats: (r) => {
    if (!r.hasSeats || r.seatsUsed == null) return null
    if (r.seatsMax && r.seatsMax > 0) return r.seatsUsed / r.seatsMax
    return r.seatsUsed / 1000
  },
  queue: (r) => r.queue,
  inflight: (r) => r.inflight,
  spend: (r) => r.spend,
  tokens: (r) => r.tokens,
  perReq: (r) => r.perReq,
}

/** 健康默认升序（差的在前），其余默认降序。 */
const ASC_FIRST: ReadonlySet<SortKey> = new Set(['health'])

type ColSort = VmTableSort & { key: SortKey }

/**
 * 点一次表头后的排序列：默认方向 → 反向 → 取消。
 * 普通点击只按这一列排；`additive`（按住 Shift）保留其他列，新列接在最后。
 */
export function nextColSort(
  sort: readonly ColSort[],
  key: SortKey,
  additive: boolean
): ColSort[] {
  const first = ASC_FIRST.has(key) ? 1 : -1
  const current = sort.find((s) => s.key === key)
  if (!current) {
    return [...(additive ? sort : []), { key, dir: first }]
  }
  if (!additive && sort.length > 1) return [{ key, dir: current.dir }]
  if (current.dir !== first) return sort.filter((s) => s.key !== key)
  return sort.map((s) =>
    s.key === key ? { key, dir: first === 1 ? -1 : 1 } : s
  )
}

function GeminiModelsCell({
  vm,
  now,
  theme = 'default',
}: {
  vm: Vm
  now: number
  theme?: VmPageTheme
}) {
  const env = vm.gemini
  if (!env) return null
  const discovered = env.models_discovered === true
  const availability = geminiModelAvailability(env)
  const count = availability.total
  const availableCount = availability.availableCount
  const exhaustedCount = availability.exhaustedCount
  const geo = env.computer_profile?.egress?.geo ?? null
  const geoChip = formatGeminiGeoChip(geo)
  const geoSource = classifyGeoSource(geo?.source)
  const displayModelId = (m: (typeof availability.models)[number]): string =>
    m.provider === 'google' ? m.publicId : m.rawId
  const modelDetailLines =
    discovered &&
    count > 0 &&
    availability.models.some(
      (m) => m.exhausted || m.remainingFraction != null || m.resetAt
    )
      ? availability.models.map((m) => {
          const status = m.exhausted
            ? '已耗尽'
            : m.remainingFraction != null
              ? `余 ${Math.round(m.remainingFraction * 100)}%`
              : '可用'
          const reset = m.resetAt
            ? `（重置 ${fmtResetClock(m.resetAt) || m.resetAt}）`
            : ''
          return `· ${displayModelId(m)}：${status}${reset}`
        })
      : []
  const titleLines = [
    discovered
      ? count > 0
        ? exhaustedCount > 0
          ? `可用模型 ${availableCount}/${count}（${exhaustedCount} 个额度耗尽）：${availability.models.map(displayModelId).join('、')}`
          : `可用模型（${count}）：${availability.models.map(displayModelId).join('、')}`
        : '已拉取模型，但当前无可调用模型'
      : '尚未拉取模型列表',
    ...modelDetailLines,
    geoChip
      ? `出口地区：${formatGeminiGeoLocation(geo)}${geoSource ? `（${geoSource.label}）` : ''}`
      : null,
  ].filter(Boolean)
  return (
    <div
      className='flex min-w-0 items-center gap-1.5 overflow-hidden'
      title={titleLines.join('\n')}
    >
      {discovered ? (
        <span
          className={cn(
            'shrink-0 font-mono tabular-nums',
            count === 0
              ? TERT
              : exhaustedCount === 0
                ? 'font-medium text-foreground'
                : availableCount === 0
                  ? 'font-medium text-[color:var(--status-bad)]'
                  : 'font-medium text-[color:var(--status-warn)]'
          )}
        >
          {exhaustedCount > 0
            ? `可用 ${availableCount}/${count} 模型`
            : `${count} 模型`}
        </span>
      ) : (
        <span className={cn('shrink-0', TERT)}>待拉取</span>
      )}
      <GeminiFamilyMiniStrip vm={vm} now={now} theme={theme} />
    </div>
  )
}

type ColCtx = {
  pureGemini: boolean
  theme: VmPageTheme
}

type Col = {
  id: string
  label: string
  sort?: SortKey
  num?: boolean
  dim?: boolean
  cell: (r: RowData, now: number, ctx: ColCtx) => ReactNode
}

const COLS: Col[] = [
  {
    id: 'account',
    label: '账号',
    cell: (r, now, ctx) => (
      <AccountCell vm={r.vm} now={now} theme={ctx.theme} />
    ),
  },
  { id: 'exit', label: '出口', cell: (r) => <ExitCell vm={r.vm} /> },
  {
    id: 'sched',
    label: '调度 · 优先级',
    cell: (r, now) => <SchedCell vm={r.vm} now={now} />,
  },
  {
    id: 'health',
    label: '健康 · 24h',
    sort: 'health',
    cell: (r) => <HealthCell vm={r.vm} />,
  },
  {
    id: '5h',
    label: '5H',
    sort: '5h',
    cell: (r, now, ctx) => (
      <QuotaCell
        vm={r.vm}
        windowKey='5h'
        w={r.win['5h'] ?? r.custom[0]}
        now={now}
        theme={ctx.theme}
      />
    ),
  },
  {
    id: '7d',
    label: '7D',
    sort: '7d',
    cell: (r, now, ctx) => (
      <QuotaCell
        vm={r.vm}
        windowKey='7d'
        w={r.win['7d'] ?? r.custom[r.win['5h'] ? 0 : 1]}
        now={now}
        theme={ctx.theme}
      />
    ),
  },
  {
    id: 'fable',
    label: 'Fable',
    sort: 'fable',
    cell: (r, now, ctx) =>
      r.vm.gemini ? (
        <GeminiModelsCell vm={r.vm} now={now} theme={ctx.theme} />
      ) : (
        <QuotaCell
          vm={r.vm}
          windowKey='fable'
          w={r.win.fable}
          now={now}
          theme={ctx.theme}
        />
      ),
  },
  {
    id: 'today',
    label: '今日请求数',
    sort: 'today',
    num: true,
    cell: (r) => (r.today ? fmtNum(r.today) : <span className={TERT}>0</span>),
  },
  {
    id: 'seats',
    label: '会话占位',
    sort: 'seats',
    num: true,
    cell: (r) =>
      !r.hasSeats ? (
        <span className={TERT}>—</span>
      ) : (
        <span
          className={cn(
            r.seatsUsed != null &&
              r.seatsMax != null &&
              r.seatsUsed >= r.seatsMax &&
              r.seatsMax > 0 &&
              'font-semibold text-[color:var(--status-warn)]'
          )}
          title={seatTitle(r.vm)}
        >
          {r.seatsUsed ?? '—'}/{r.seatsMax ?? '不限'}
        </span>
      ),
  },
  {
    id: 'queue',
    label: '排队',
    sort: 'queue',
    num: true,
    cell: (r) =>
      r.queue == null ? (
        <span className={TERT} title='未上报排队数'>
          —
        </span>
      ) : r.queue ? (
        <b className='text-[color:var(--status-warn)]'>{r.queue}</b>
      ) : (
        <span className={TERT}>0</span>
      ),
  },
  {
    id: 'inflight',
    label: '请求中',
    sort: 'inflight',
    num: true,
    cell: (r) => {
      const cap = Number(r.vm.max_concurrency) || 0
      const tip =
        r.inflight == null
          ? undefined
          : `当前执行中请求 ${r.inflight}/${cap > 0 ? cap : '不限'}`
      return r.inflight == null ? (
        <span className={TERT}>—</span>
      ) : r.inflight ? (
        <span title={tip}>{r.inflight}</span>
      ) : (
        <span className={TERT} title={tip}>
          0
        </span>
      )
    },
  },
  {
    id: 'spend',
    label: '全周期总消耗',
    sort: 'spend',
    num: true,
    cell: (r) => (
      <b title={vmLifetimeCostTooltip(r.vm)}>{fmtUsd(r.spend, 2)}</b>
    ),
  },
  {
    id: 'tokens',
    label: 'Token',
    sort: 'tokens',
    num: true,
    dim: true,
    cell: (r) => (r.tokens ? fmtNum(r.tokens) : '—'),
  },
  {
    id: 'perReq',
    label: '$/请求',
    sort: 'perReq',
    num: true,
    dim: true,
    cell: (r) => (r.perReq == null ? '—' : `$${r.perReq.toFixed(3)}`),
  },
]

function ProdCell({
  vm,
  now,
  customWidth,
  mobile = false,
  split = false,
  showSlotCode = true,
  theme = 'default',
  expanded = false,
  detailId,
  selectable = false,
  onPrimaryAction,
  onPrimaryShiftEnter,
}: {
  vm: Vm
  now: number
  customWidth: boolean
  mobile?: boolean
  /** 账号、出口在单独的列里时（次要信息常显），这里只留槽位本身。 */
  split?: boolean
  showSlotCode?: boolean
  theme?: VmPageTheme
  expanded?: boolean
  detailId?: string
  selectable?: boolean
  onPrimaryAction?: (e: MouseEvent<HTMLButtonElement>) => void
  onPrimaryShiftEnter?: () => void
}) {
  const truncatePrimary = customWidth || mobile
  const email = slotRawEmail(vm)
  const growCls =
    truncatePrimary && (email || mobile || vm.gemini) ? 'flex-1' : undefined
  const code = slotCodeOf(vm)
  const customName = slotCustomName(vm)
  const nonAutoId = !code && vm.id && !isAutoSlotName(vm.id) ? vm.id : ''
  const fallbackPrimary = customName || nonAutoId || slotUnboundLabel(vm)
  const isUnboundPrimary = !email && !customName && !nonAutoId
  const fullPlan = vm.gemini ? geminiPlanLabel(vm.gemini.account) : null
  const plan = vm.gemini
    ? compactGeminiPlanBadge(fullPlan)
    : claudeTier(vm).label
  const idSummary = Array.from(
    new Set([code, email, customName, vm.id].filter(Boolean))
  ).join(' · ')
  const primaryTitle = vm.gemini
    ? idSummary
    : split
      ? idSummary || vm.id
      : [idSummary || vm.id, slotAccountSummary(vm, now), slotExitSummary(vm)]
          .filter(Boolean)
          .join('\n')
  return (
    <>
      <PlatformMark vm={vm} />
      {showSlotCode && code ? <SlotCodeBadge code={code} /> : null}
      {/* 平板（md–lg，侧栏展开）首列放在邮箱前：长邮箱只会截掉邮箱尾部，状态和生图可用标签始终可见。 */}
      {isCodexVm(vm) ? (
        <span
          data-degradation-in='first'
          className='hidden shrink-0 items-center gap-1 md:max-lg:inline-flex'
        >
          <OpenAiDegradationBadge vm={vm} compact />
        </span>
      ) : null}
      {!mobile && plan && plan !== '—' ? (
        <span
          className={cn(
            'shrink-0 rounded-[3px] px-1 font-mono text-[10px] leading-[1.5] font-semibold',
            tierVisual(vm).badge
          )}
          title={vm.gemini ? (fullPlan ?? undefined) : undefined}
        >
          {plan}
        </span>
      ) : null}
      <button
        type='button'
        data-vm-row-trigger
        aria-expanded={selectable ? undefined : expanded}
        aria-controls={selectable ? undefined : detailId}
        onClick={onPrimaryAction}
        onKeyDown={(e) => {
          if (e.key === 'Enter' && e.shiftKey && onPrimaryShiftEnter) {
            e.preventDefault()
            onPrimaryShiftEnter()
          }
        }}
        className={cn(
          'flex min-h-6 min-w-6 cursor-pointer items-center text-left hover:underline focus-visible:outline-2 focus-visible:outline-ring pointer-coarse:min-h-11 pointer-coarse:min-w-11',
          truncatePrimary ? 'min-w-0' : 'shrink-0',
          growCls
        )}
        title={vm.gemini ? primaryTitle || vm.id : primaryTitle}
      >
        <span
          className={cn(
            !email && isUnboundPrimary
              ? 'font-medium text-muted-foreground'
              : 'font-semibold',
            truncatePrimary ? 'min-w-0 truncate' : 'shrink-0',
            growCls
          )}
        >
          {email || fallbackPrimary}
        </span>
      </button>
      {email && customName ? (
        <span
          className={cn(
            'text-[11px] text-muted-foreground',
            mobile
              ? 'max-w-[3.5rem] shrink-0 truncate'
              : customWidth
                ? 'min-w-0 shrink truncate'
                : 'shrink-0'
          )}
          title={vm.gemini ? `${customName} · ${vm.id}` : primaryTitle}
        >
          {customName}
        </span>
      ) : null}
      {/* 多枚次要徽章在行尾流式预留空间并可横滚，避免压盖长邮箱或被裁切；窄屏（<md）走展开明细或「次要信息常显」。 */}
      {!split && !mobile ? (
        <span
          data-unpinned-exit-overlay
          className={cn(
            'ml-auto flex max-w-[55%] shrink-0 items-center gap-1.5 overflow-x-auto pl-2',
            'opacity-0 transition-opacity duration-150 motion-reduce:transition-none',
            'group-focus-within:opacity-100 group-hover:opacity-100 group-aria-expanded:opacity-100',
            'pointer-coarse:pl-1 pointer-coarse:opacity-100',
            !customWidth && 'pointer-coarse:max-w-none'
          )}
        >
          <AccountBadges vm={vm} now={now} theme={theme} />
          <ExitCell vm={vm} />
        </span>
      ) : null}
    </>
  )
}

function AccountBadges({
  vm,
  now,
  theme,
}: {
  vm: Vm
  now: number
  theme: VmPageTheme
}) {
  const actions = useVmActions()
  const qc = useQueryClient()
  const isAfoMode =
    actions.isAfoMode ??
    (() => {
      const me = qc.getQueryData?.(meQueryOptions().queryKey)
      return me?.backend_mode === 'afo' || me?.afo_mode?.enabled === true
    })()
  const crag = (vm.resolved_dataplane ?? vm.dataplane) === 'crag'
  return (
    <>
      {vm.gemini ? (
        <>
          <GeminiCreditsBadge vm={vm} compact theme={theme} />
          {vm.gemini.auth_method === 'api_key' ? (
            <span
              className='shrink-0 rounded-[3px] bg-zinc-200 px-1 font-mono text-[10px] leading-[1.5] font-semibold text-zinc-700 dark:bg-zinc-300/20 dark:text-zinc-300'
              title='认证方式：API Key'
            >
              API Key
            </span>
          ) : null}
        </>
      ) : (
        <span
          className={cn(
            'shrink-0 rounded-[3px] px-1 font-mono text-[10px] leading-[1.5] font-semibold',
            crag
              ? 'bg-orange-200 text-orange-900 dark:bg-orange-400/20 dark:text-orange-300'
              : 'bg-zinc-200 text-zinc-700 dark:bg-zinc-300/20 dark:text-zinc-300'
          )}
          title='当前内核'
        >
          {crag ? 'crag' : '默认'}
        </span>
      )}
      {vm.warmup ? (
        <span
          className={cn(
            'shrink-0 rounded-[3px] px-1 font-mono text-[10px] leading-[1.5] font-semibold',
            vm.warmup.phase === 'abnormal'
              ? 'bg-red-200 text-red-900 dark:bg-red-400/20 dark:text-red-300'
              : vm.warmup.phase === 'paused'
                ? 'bg-amber-200 text-amber-900 dark:bg-amber-400/20 dark:text-amber-300'
                : 'bg-sky-200 text-sky-900 dark:bg-sky-400/20 dark:text-sky-300'
          )}
          title={`${warmupPhaseLabel[vm.warmup.phase]} · 累计 ${vm.warmup.accumulated_minutes} 分钟 · 目标 ${vm.warmup.target_rpm} RPM${vm.warmup.last_fatal_at ? ` · 最近一次严重错误 ${fmtExpiresAt(vm.warmup.last_fatal_at)}` : ''}`}
        >
          {warmupPhaseLabel[vm.warmup.phase]}
        </span>
      ) : null}
      <NodePoolBadges
        pools={vm.pools}
        maxVisible={1}
        compact
        className='shrink-0'
      />
      <GeminiMockBadge vm={vm} compact />
      <SupplierBadge
        vm={vm}
        compact
        showUntagged={isAfoMode}
        onClick={
          actions.openSupplierTag
            ? () => actions.openSupplierTag?.(vm)
            : undefined
        }
      />
      <SubscriptionExpiryBadge
        vm={vm}
        now={now}
        compact
        onClick={
          actions.openSubscriptionExpiry
            ? () => actions.openSubscriptionExpiry?.(vm)
            : undefined
        }
      />
    </>
  )
}

/**
 * 「次要信息常显」时，账号（邮箱 · 运行方式 · 凭证 · 机器）和出口各占一列，有表头、上下对齐，
 * 不再挤在槽位格里；内容和原来悬停时出现的一样。不常显时账号与出口摘要放在槽位名的悬停提示里，
 * 出口芯片以不占布局宽度的右侧悬浮层保留（悬停 / 聚焦 / 展开时显示并可点击探测）。
 * Gemini 的账号徽章与出口地区也遵循相同的列 / 浮层契约。
 */
function slotAccountSummary(vm: Vm, now: number): string {
  const email = slotRawEmail(vm)
  const registration = credentialRegistrationOf(vm)
  const node = vm.node_name || vm.node_id || 'local'
  const sub = resolveSubscriptionExpiry(vm, now)
  return [
    email || '未绑定邮箱',
    vm.runtime_type === 'host' ||
    (vm.runtime as { type?: unknown } | undefined)?.type === 'host'
      ? '宿主机'
      : vm.runtime_type === 'kvm'
        ? 'kvm'
        : 'vm',
    registration === 'none' ? '无凭证' : registration,
    node,
    sub ? `订阅 ${sub.detailText}` : null,
  ]
    .filter(Boolean)
    .join(' · ')
}

function slotExitSummary(vm: Vm): string {
  const named = proxyNamedLabel(vm.proxy, localProxyOptsFromProxy(vm.proxy))
  if (!named || named === '—') return ''
  const lat =
    vm.proxy?.blocked_reason === 'ipv6_disabled'
      ? 'IPv6 已关闭'
      : vm.proxy?.latency_ms != null
        ? `${vm.proxy.latency_ms}ms`
        : ''
  return lat ? `出口 · ${named} · ${lat}` : `出口 · ${named}`
}

function AccountCell({
  vm,
  now,
  theme,
}: {
  vm: Vm
  now: number
  theme: VmPageTheme
}) {
  const email = slotRawEmail(vm)
  const registration = credentialRegistrationOf(vm)
  const node = vm.node_name || vm.node_id || 'local'
  return (
    <>
      {!vm.gemini ? (
        <>
          <span
            className='max-w-[200px] shrink-0 truncate text-[11.5px] text-muted-foreground'
            title={email}
          >
            {email || '未绑定邮箱'}
          </span>
          <span className='flex shrink-0 items-center gap-1 text-[11px] text-muted-foreground'>
            <span>
              {vm.runtime_type === 'host' ||
              (vm.runtime as { type?: unknown } | undefined)?.type === 'host'
                ? '宿主机'
                : vm.runtime_type === 'kvm'
                  ? 'kvm'
                  : 'vm'}
            </span>
            <span aria-hidden>·</span>
            <span>{registration === 'none' ? '无凭证' : registration}</span>
            <span aria-hidden>·</span>
            <span className='max-w-[96px] truncate' title={node}>
              {node}
            </span>
          </span>
        </>
      ) : null}
      <AccountBadges vm={vm} now={now} theme={theme} />
    </>
  )
}

function ExitCell({ vm }: { vm: Vm }) {
  if (!vm.gemini) return <ProxyChip vm={vm} compact />
  const geo = vm.gemini.computer_profile?.egress?.geo ?? null
  const geoChip = formatGeminiGeoChip(geo)
  const geoSource =
    classifyGeoSource(geo?.source) ??
    (geo && (geo.city || geo.region || geo.country || geo.iso3166)
      ? ({ kind: 'measured', label: '实测' } as const)
      : null)
  const egressIp = String(
    vm.gemini.computer_profile?.egress?.request_ip_address ||
      vm.gemini.computer_profile?.egress?.bound_ip ||
      ''
  ).trim()
  const geoTitle = geoChip
    ? [
        formatGeminiGeoLocation(geo),
        geoSource ? `来源：${geoSource.label}` : null,
        egressIp ? `出口 IP：${egressIp}` : null,
      ]
        .filter(Boolean)
        .join(' · ')
    : undefined
  return (
    <>
      <ProxyChip vm={vm} compact />
      {geoChip ? (
        <span
          className={cn(
            'shrink-0 rounded-[3px] border px-1 font-mono text-[10px] leading-[1.5]',
            geoSource?.kind === 'fallback'
              ? 'border-dashed border-border/70 text-muted-foreground'
              : 'border-border/60 bg-muted/50 text-foreground/80'
          )}
          title={geoTitle}
        >
          {geoChip}
        </span>
      ) : null}
    </>
  )
}

type Agg = {
  n: number
  gemini: number
  ok: number
  req: number
  today: number
  spend: number
  used: number
  cap: number
  cappedUsed: number
  unlimitedSeats: number
  queue: number
  unknownQueue: number
  unknownSeats: number
  queued: number
  restricted: number
  by: Record<VmZone, number>
  top: RowData | null
}

function aggregate(rows: RowData[], accounts?: UsageAccountRow[]): Agg {
  const a: Agg = {
    n: rows.length,
    gemini: 0,
    ok: 0,
    req: 0,
    today: 0,
    spend: sumVmLifetimeUsage(
      rows.map((row) => row.vm),
      accounts
    ).cost,
    used: 0,
    cap: 0,
    cappedUsed: 0,
    unlimitedSeats: 0,
    queue: 0,
    unknownQueue: 0,
    unknownSeats: 0,
    queued: 0,
    restricted: 0,
    by: emptyZoneCounts(),
    top: null,
  }
  for (const r of rows) {
    if (r.vm.gemini) a.gemini++
    a.ok += r.hOk
    a.req += r.hReq
    a.today += r.today
    a.used += r.seatsUsed ?? 0
    if (r.hasSeats && r.seatsMax != null && r.seatsMax > 0) {
      a.cap += r.seatsMax
      a.cappedUsed += r.seatsUsed ?? 0
    } else if (r.hasSeats && r.seatsMax == null) {
      a.unlimitedSeats++
    }
    a.queue += r.queue ?? 0
    if (r.queue == null) a.unknownQueue++
    if ((r.hasSeats || r.vm.gemini) && r.seatsUsed == null) a.unknownSeats++
    if (r.queue) a.queued++
    a.by[zoneOf(r.vm)]++
    if (isRestrictedSchedule(r.vm)) a.restricted++
    if (r.spend && (!a.top || r.spend > a.top.spend)) a.top = r
  }
  return a
}

const aggPct = (a: Agg) => (a.req ? (a.ok / a.req) * 100 : null)

function Kpi({
  k,
  v,
  x,
  tone,
}: {
  k: string
  v: ReactNode
  x: ReactNode
  tone?: string
}) {
  return (
    <div className='min-w-0 border-border/60 px-3 py-1.5 max-sm:border-t sm:max-lg:border-t lg:flex-1 lg:border-t-0 lg:border-l lg:py-0 lg:first:border-l-0 sm:max-lg:[&:not(:nth-child(3n+1))]:border-l max-sm:[&:nth-child(-n+2)]:border-t-0 sm:max-lg:[&:nth-child(-n+3)]:border-t-0 max-sm:[&:nth-child(even)]:border-l'>
      <div className='text-[11px] text-muted-foreground'>{k}</div>
      <div className='flex items-baseline gap-2 whitespace-nowrap'>
        <b className={cn('font-mono text-[15px] tabular-nums', tone)}>{v}</b>
        <span className='truncate text-[11px] text-muted-foreground'>{x}</span>
      </div>
    </div>
  )
}

function summaryTopLabel(vm: Vm, showSlotCode: boolean): string {
  const email = slotRawEmail(vm)
  const custom = slotCustomName(vm)
  const code = slotCodeOf(vm)
  if (showSlotCode && code) return code
  if (email) return email
  if (custom) return custom
  if (!code && vm.id && !isAutoSlotName(vm.id)) return vm.id
  return slotUnboundLabel(vm)
}

function SummaryBar({
  a,
  showSlotCode = true,
  ops = false,
}: {
  a: Agg
  showSlotCode?: boolean
  ops?: boolean
}) {
  const pct = aggPct(a)
  return (
    <section
      aria-label='全局汇总'
      data-ops-summary={ops ? 'true' : undefined}
      className={cn(
        'grid grid-cols-2 bg-card sm:grid-cols-3 lg:flex lg:flex-wrap lg:gap-y-2',
        ops
          ? 'rounded-[6px] border border-border py-0.5 lg:min-h-[54px] lg:items-center lg:px-1.5 lg:py-2'
          : 'rounded-lg border border-border/60 py-0.5 lg:py-2'
      )}
    >
      <Kpi
        k='可用'
        v={
          <>
            {a.by.available}
            <span className='text-muted-foreground'>/{a.n}</span>
          </>
        }
        x={[
          a.restricted > 0 ? `含受限 ${a.restricted}` : '',
          a.gemini
            ? a.n === a.gemini
              ? `Google ${a.gemini}`
              : `Google ${a.gemini} · 其他 ${a.n - a.gemini}`
            : '',
          `不可用 ${a.by.unavailable}`,
        ]
          .filter(Boolean)
          .join(' · ')}
      />
      <Kpi
        k='24h 成功率'
        v={fmtHealthPct(pct)}
        x={`失败 ${fmtNum(a.req - a.ok)}`}
        tone={HEALTH_FG[healthTone(pct)]}
      />
      <Kpi
        k='近 24h 请求'
        v={fmtNum(a.req)}
        x={`北京时间今日 ${fmtNum(a.today)}`}
      />
      <Kpi
        k='全周期总消耗'
        v={a.spend ? fmtUsd(a.spend, 2) : '—'}
        x={
          a.top
            ? `最高 ${summaryTopLabel(a.top.vm, showSlotCode)} ${fmtUsd(a.top.spend, 2)}`
            : ''
        }
      />
      <Kpi
        k='会话占位'
        v={
          <>
            {a.unknownSeats ? '—' : a.used}
            <span className='text-muted-foreground'>
              /{a.unlimitedSeats > 0 ? '不限' : a.cap}
            </span>
          </>
        }
        x={
          a.unknownSeats
            ? `${a.unknownSeats} 台未上报`
            : a.unlimitedSeats > 0
              ? a.cap > 0
                ? `限额 ${a.cappedUsed}/${a.cap} · ${a.unlimitedSeats} 台不限`
                : `${a.unlimitedSeats} 台不限`
              : a.cap
                ? `${Math.round((a.used / a.cap) * 100)}%`
                : ''
        }
      />
      <Kpi
        k='排队'
        v={a.unknownQueue ? '—' : a.queue}
        x={
          a.unknownQueue
            ? `${a.unknownQueue} 台未上报`
            : a.queued
              ? `${a.queued} 台有排队`
              : '无排队'
        }
        tone={a.queue ? 'text-[color:var(--status-warn)]' : undefined}
      />
    </section>
  )
}

/** 主题 2（现代 SaaS 运维台）顶部 6-KPI 汇总条，与列表复用同一套聚合口径（SSOT）。 */
export function VmOpsSummaryStrip({
  vms,
  accounts,
  showSlotCode = true,
}: {
  vms: Vm[]
  accounts?: UsageAccountRow[]
  showSlotCode?: boolean
}) {
  const total = useMemo(
    () =>
      aggregate(
        vms.map((vm) => rowData(vm, accounts)),
        accounts
      ),
    [vms, accounts]
  )
  return <SummaryBar a={total} showSlotCode={showSlotCode} ops />
}

function ToggleBtn({
  on,
  onClick,
  icon: Icon,
  children,
}: {
  on: boolean
  onClick: () => void
  icon: typeof Eye
  children: ReactNode
}) {
  return (
    <Button
      type='button'
      size='sm'
      variant={on ? 'default' : 'outline'}
      aria-pressed={on}
      className='h-7 gap-1 px-2 text-xs'
      onClick={onClick}
    >
      <Icon className='size-3.5' />
      {children}
    </Button>
  )
}

type ColStorage = ReturnType<typeof scopedColStorage>

function useFirstColWidth(storage: ColStorage) {
  const [width, setWidthState] = useState<number | null>(() =>
    readFirstColWidth(storage)
  )
  const setWidth = useCallback(
    (next: number | null | ((prev: number | null) => number | null)) => {
      setWidthState((prev) => {
        const resolved = typeof next === 'function' ? next(prev) : next
        const clamped = resolved == null ? null : clampFirstColWidth(resolved)
        writeFirstColWidth(clamped, storage)
        return clamped
      })
    },
    [storage]
  )
  return [width, setWidth] as const
}

/** 可移动列宽：按列 id 存取；清空后 removeItem，与首列存储互不干扰。 */
function useDataColWidths(storage: ColStorage) {
  const [widths, setWidthsState] = useState<Record<string, number>>(() =>
    readDataColWidths(storage)
  )
  const setWidth = useCallback(
    (key: string, next: number | null) => {
      setWidthsState((prev) => {
        const out = { ...prev }
        if (next == null) delete out[key]
        else out[key] = clampDataColWidth(next)
        writeDataColWidths(out, storage)
        return out
      })
    },
    [storage]
  )
  const resetWidths = useCallback(() => {
    writeDataColWidths({}, storage)
    setWidthsState({})
  }, [storage])
  return [widths, setWidth, resetWidths] as const
}

function useColOrder(storage: ColStorage) {
  const [order, setOrderState] = useState(() => readColOrder(storage))
  const setOrder = (next: string[]) => {
    writeColOrder(next, storage)
    setOrderState(next)
  }
  return [order, setOrder] as const
}

function useHiddenCols(storage: ColStorage) {
  const [hidden, setHiddenState] = useState(() => readHiddenCols(storage))
  const setHidden = (next: string[]) => {
    writeHiddenCols(next, storage)
    setHiddenState(next)
  }
  return [hidden, setHidden] as const
}

/** 所有可移动列表头共用把手，调宽手势不冒泡为换序拖动。 */
function ColResizer({
  id,
  width,
  resizing,
  min = DATA_COL_MIN_WIDTH,
  max = DATA_COL_MAX_WIDTH,
  valueNow,
  label = '拖拽调整该列宽度，双击或按 Home 键恢复默认',
  title = '拖拽调整列宽；双击或按 Home 恢复默认',
  activeBar = width != null,
  onPointerDown,
  onReset,
  onKeyDown,
}: {
  id: string
  width?: number
  resizing: boolean
  min?: number
  max?: number
  valueNow?: number
  label?: string
  title?: string
  activeBar?: boolean
  onPointerDown: (e: ReactPointerEvent<HTMLDivElement>) => void
  onReset: () => void
  onKeyDown: (e: KeyboardEvent<HTMLDivElement>) => void
}) {
  return (
    <div
      role='separator'
      aria-orientation='vertical'
      aria-label={label}
      aria-valuemin={min}
      aria-valuemax={max}
      aria-valuenow={valueNow ?? width ?? min}
      tabIndex={0}
      data-col-resizer={id}
      draggable={false}
      onDragStart={(e) => {
        e.preventDefault()
        e.stopPropagation()
      }}
      title={title}
      onPointerDown={onPointerDown}
      onDoubleClick={(e) => {
        e.preventDefault()
        e.stopPropagation()
        onReset()
      }}
      onClick={(e) => e.stopPropagation()}
      onKeyDown={onKeyDown}
      className='group/resizer absolute top-0 right-0 z-[3] flex h-full w-2.5 cursor-col-resize touch-none items-center justify-center outline-none select-none focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-ring'
    >
      <span
        aria-hidden
        className={cn(
          'h-4 w-[2px] rounded-full transition-colors duration-150 motion-reduce:transition-none',
          resizing
            ? 'h-full bg-primary'
            : activeBar
              ? 'bg-primary/60 group-hover/resizer:h-full group-hover/resizer:bg-primary group-focus-visible/resizer:h-full group-focus-visible/resizer:bg-primary'
              : 'bg-border/70 group-hover/resizer:h-full group-hover/resizer:bg-primary group-focus-visible/resizer:h-full group-focus-visible/resizer:bg-primary'
        )}
      />
    </div>
  )
}

type VmTableRowProps = {
  r: RowData
  accounts?: UsageAccountRow[]
  now: number
  open: boolean
  selected: boolean
  selectable: boolean
  onToggleSelect?: (id: string, shiftKey: boolean) => void
  isOps: boolean
  isMobile: boolean
  customWidth: boolean
  accountCol: boolean
  showSlotCode: boolean
  theme: VmPageTheme
  stickyLeft: string
  detailLeft: string
  firstLeft: string
  visibleCols: readonly Col[]
  colCtx: ColCtx
  onRowClick: (e: MouseEvent<HTMLElement>, vm: Vm) => void
  onRowKeyDown: (e: KeyboardEvent<HTMLElement>, vm: Vm) => void
  onRunRowAction: (e: { shiftKey?: boolean }, vm: Vm) => void
  onToggleExpand: (id: string) => void
  onOpenDetail: (vm: Vm) => void
  virtualIndex?: number
  measureElement?: (el: HTMLDivElement | null) => void
}

const VmTableRow = memo(function VmTableRow({
  r,
  accounts,
  now,
  open,
  selected,
  selectable,
  onToggleSelect,
  isOps,
  isMobile,
  customWidth,
  accountCol,
  showSlotCode,
  theme,
  stickyLeft,
  detailLeft,
  firstLeft,
  visibleCols,
  colCtx,
  onRowClick,
  onRowKeyDown,
  onRunRowAction,
  onToggleExpand,
  onOpenDetail,
  virtualIndex,
  measureElement,
}: VmTableRowProps) {
  const vm = r.vm
  const dim = vmManuallyOff(vm)
  const detailId = `vm-row-detail-${vm.id}`
  const max = claudeTier(vm).key === 'max'
  const edgeShadow = cn(
    max && 'shadow-[inset_2px_0_0_var(--tier-max-border)]',
    vm.gemini && 'shadow-[inset_2px_0_0_var(--tier-gemini-border)]'
  )
  return (
    <div
      ref={measureElement}
      data-index={virtualIndex}
      role='rowgroup'
      className='col-span-full grid grid-cols-subgrid'
    >
      <div
        data-vm-row
        role='row'
        aria-expanded={open}
        aria-selected={selectable ? selected : undefined}
        onClick={(e) => onRowClick(e, vm)}
        onKeyDown={(e) => onRowKeyDown(e, vm)}
        className={cn(
          'group relative col-span-full grid cursor-pointer grid-cols-subgrid border-b border-[color:var(--hairline)] bg-[var(--row-bg)] [--row-bg:var(--card)] pointer-coarse:h-12',
          isOps ? 'h-[32px]' : 'h-[38px]',
          isOps
            ? 'hover:[--row-bg:var(--ops-row-hover)]'
            : 'hover:[--row-bg:color-mix(in_oklab,var(--muted)_55%,var(--card))]',
          open &&
            (isOps
              ? '[--row-bg:var(--ops-row-open)]'
              : '[--row-bg:color-mix(in_oklab,var(--muted)_75%,var(--card))]'),
          selected &&
            '[--row-bg:color-mix(in_oklab,var(--primary)_12%,var(--card))]'
        )}
      >
        {selectable ? (
          <div
            role='cell'
            className={cn(
              stickyLeft,
              'left-0 flex items-center justify-center',
              edgeShadow
            )}
          >
            <Checkbox
              checked={selected}
              aria-label={`选择 ${vm.name || vm.id}`}
              onClick={(e) => {
                e.stopPropagation()
                onToggleSelect?.(vm.id, e.shiftKey)
              }}
            />
          </div>
        ) : null}
        <div
          role='cell'
          className={cn(
            stickyLeft,
            detailLeft,
            'flex items-center justify-center',
            !selectable && edgeShadow
          )}
        >
          <Button
            type='button'
            size='icon'
            variant='ghost'
            className='size-6 text-muted-foreground hover:text-foreground pointer-coarse:after:min-h-11 pointer-coarse:after:min-w-11'
            title='打开详情页（Shift+Enter）'
            aria-label={`打开 ${vm.id} 详情页`}
            onClick={() => onOpenDetail(vm)}
          >
            <ExternalLink className='size-3.5' />
          </Button>
        </div>
        <div
          role='cell'
          className={cn(
            stickyLeft,
            firstLeft,
            'flex min-w-0 items-center overflow-hidden border-r border-[color:var(--hairline)] whitespace-nowrap',
            isMobile ? 'gap-1 px-1.5' : 'gap-1.5 px-2',
            // 手动关闭时淡出首列，但平板放在首列的模型降级徽章保持原色（与调度列一致）。
            dim && '[&>*:not([data-degradation-in])]:opacity-50'
          )}
        >
          <ProdCell
            vm={vm}
            now={now}
            customWidth={customWidth}
            mobile={isMobile}
            split={accountCol}
            showSlotCode={showSlotCode}
            theme={theme}
            expanded={open}
            detailId={detailId}
            selectable={selectable}
            onPrimaryAction={(e) => onRunRowAction(e, vm)}
            onPrimaryShiftEnter={() => onOpenDetail(vm)}
          />
        </div>
        {visibleCols.map((c) => (
          <div
            key={c.id}
            role='cell'
            data-col-id={c.id}
            data-account-cell={c.id === 'account' || undefined}
            data-exit-cell={c.id === 'exit' || undefined}
            className={cn(
              'flex min-w-0 items-center gap-[7px] overflow-hidden px-2 whitespace-nowrap',
              c.num && NUM,
              c.dim && 'text-muted-foreground',
              // 调度列保持可读，其余在关闭时淡出。
              dim && c.id !== 'sched' && 'opacity-50'
            )}
          >
            {c.cell(r, now, colCtx)}
          </div>
        ))}
        <div
          role='cell'
          className='flex items-center justify-end gap-px pr-1 pointer-coarse:gap-1 pointer-coarse:pr-2'
        >
          <Button
            type='button'
            size='icon'
            variant='ghost'
            className='size-6 text-muted-foreground pointer-coarse:size-11 pointer-coarse:after:right-0 pointer-coarse:after:left-auto pointer-coarse:after:min-h-11 pointer-coarse:after:min-w-11 pointer-coarse:after:translate-x-0'
            aria-expanded={open}
            aria-controls={detailId}
            aria-label={`${open ? '收起' : '展开'} ${vm.id} 明细`}
            title='展开明细（Enter）'
            onClick={() => onToggleExpand(vm.id)}
          >
            <ChevronDown
              className={cn(
                'size-3.5 transition-transform duration-150 motion-reduce:transition-none',
                open && 'rotate-180'
              )}
            />
          </Button>
          <span className={SEC}>
            <VmActionMenu
              vm={vm}
              className='pointer-coarse:after:left-0 pointer-coarse:after:translate-x-0'
            />
          </span>
        </div>
      </div>
      {open ? (
        <div
          role='row'
          className={cn(
            'col-span-full',
            isOps ? 'bg-[color:var(--ops-drawer-bg)]' : 'bg-muted/40'
          )}
        >
          <div
            role='cell'
            className='sticky left-0 max-w-[calc(100vw-2rem)] md:static md:max-w-none'
          >
            <VmRowDetail
              id={detailId}
              vm={vm}
              accounts={accounts}
              now={now}
              theme={theme}
              onOpenDetail={() => onOpenDetail(vm)}
            />
          </div>
        </div>
      ) : null}
    </div>
  )
})

/** 表格每页行数；不足一页时不出现翻页条，和旧版一样。 */
export const VM_TABLE_PAGE_SIZE = 50

export function VmTable({
  vms,
  colScope = 'all',
  page = 1,
  onPageChange,
  onPageIds,
  initialSort,
  onSortChange,
  accounts,
  zoom = 100,
  showSlotCode = true,
  theme = 'default',
  hideSummary = false,
  selection,
}: {
  vms: Vm[]
  /** 列宽、顺序、显隐按范围各记一份；换范围时由调用方用 `key` 重建。 */
  colScope?: string
  page?: number
  /** 不传则不分页。 */
  onPageChange?: (page: number) => void
  /** 本页实际行序（含表头排序），供批量勾选使用。 */
  onPageIds?: (ids: string[]) => void
  /** 排序列，靠前的优先；不认识的列忽略。 */
  initialSort?: readonly VmTableSort[]
  onSortChange?: (sort: VmTableSort[]) => void
  accounts?: UsageAccountRow[]
  /** 列表放大，100–200。100 为原尺寸。 */
  zoom?: number
  showSlotCode?: boolean
  theme?: VmPageTheme
  /** 主题 2 页面顶层已展示 6-KPI 汇总条时隐藏表内重复汇总。 */
  hideSummary?: boolean
  selection?: VmBatchSelection
}) {
  const isOps = theme === 'ops'
  const isMobile = useIsMobile()
  const actions = useVmActions()
  const now = useNow()
  const [sort, setSort] = useState<ColSort[]>(() =>
    (initialSort ?? []).filter((s): s is ColSort =>
      Object.prototype.hasOwnProperty.call(SORT_VALUE, s.key)
    )
  )
  const [expanded, setExpanded] = useState<ReadonlySet<string>>(() => new Set())
  const [grouped, setGrouped] = useBoolFlag('kin.vm.list-group', false)
  const [pinSec, setPinSec] = useBoolFlag('kin.vm.list-pin-sec', false)
  const colStorage = useMemo(() => scopedColStorage(colScope), [colScope])
  const [firstColWidth, setFirstColWidth] = useFirstColWidth(colStorage)
  const [dataColWidths, setDataColWidth, resetDataColWidths] =
    useDataColWidths(colStorage)
  const [colOrder, setColOrder] = useColOrder(colStorage)
  const [hiddenCols, setHiddenCols] = useHiddenCols(colStorage)
  const [draggingCol, setDraggingCol] = useState<string | null>(null)
  const [colDrop, setColDrop] = useState<{
    id: string
    side: 'before' | 'after'
  } | null>(null)
  const [resizing, setResizing] = useState(false)
  const firstColHeaderRef = useRef<HTMLDivElement | null>(null)
  const dragCleanupRef = useRef<(() => void) | null>(null)
  const [collapsed, setCollapsed] = useState<ReadonlySet<VmZone>>(
    () => new Set<VmZone>(['unavailable'])
  )

  useEffect(() => {
    return () => {
      dragCleanupRef.current?.()
      dragCleanupRef.current = null
    }
  }, [])

  const toggleGroup = (k: VmZone) =>
    setCollapsed((prev) => {
      const next = new Set(prev)
      if (next.has(k)) next.delete(k)
      else next.add(k)
      return next
    })

  const pureGemini = vms.length > 0 && vms.every((vm) => Boolean(vm.gemini))

  const rows = useMemo(() => {
    const list = vms.map((vm) => rowData(vm, accounts, now))
    if (!sort.length) return list
    const read = sort.map(({ key }) =>
      key === 'fable' && pureGemini
        ? (r: RowData) =>
            r.vm.gemini?.models_discovered
              ? geminiModelAvailability(r.vm.gemini).availableCount
              : null
        : SORT_VALUE[key]
    )
    // 维持二态强序：可用在前、受限自动沉底，不可用在后；无数据排在同子组末尾。
    return list
      .map((r, i) => ({ r, i, v: read.map((f) => f(r)) }))
      .sort((a, b) => {
        const ua = availabilityStateOf(a.r.vm) === 'unavailable'
        const ub = availabilityStateOf(b.r.vm) === 'unavailable'
        if (ua !== ub) return ua ? 1 : -1
        if (!ua) {
          const ra = isRestrictedSchedule(a.r.vm)
          const rb = isRestrictedSchedule(b.r.vm)
          if (ra !== rb) return ra ? 1 : -1
        } else {
          const da = vmCredDead(a.r.vm)
          const db = vmCredDead(b.r.vm)
          if (da !== db) return da ? 1 : -1
        }
        for (const [n, { dir }] of sort.entries()) {
          const va = a.v[n]
          const vb = b.v[n]
          if (va == null && vb == null) continue
          if (va == null || vb == null) return va == null ? 1 : -1
          if (va !== vb) return dir * (va - vb)
        }
        return a.i - b.i
      })
      .map((x) => x.r)
  }, [vms, accounts, sort, pureGemini, now])

  const total = useMemo(() => aggregate(rows, accounts), [rows, accounts])
  const colCtx = useMemo<ColCtx>(
    () => ({
      pureGemini: total.gemini > 0 && total.gemini === total.n,
      theme,
    }),
    [total.gemini, total.n, theme]
  )
  const allSections = useMemo(
    () =>
      grouped
        ? ZONES.map(({ key: k }) => {
            const list = rows.filter((r) => zoneOf(r.vm) === k)
            return {
              key: k,
              rows: list,
              agg: aggregate(list, accounts),
              head: true,
            }
          }).filter((g) => g.rows.length)
        : [{ key: 'all' as const, rows, agg: total, head: false }],
    [grouped, rows, accounts, total]
  )
  const pages = onPageChange
    ? Math.max(1, Math.ceil(rows.length / VM_TABLE_PAGE_SIZE))
    : 1
  const currentPage = Math.min(page, pages)
  // 先分组排序再切页：组头的台数和汇总仍按整组算，只有行按页显示。
  const sections = useMemo(() => {
    if (pages === 1) return allSections.map((g) => ({ ...g, pageRows: g.rows }))
    const start = (currentPage - 1) * VM_TABLE_PAGE_SIZE
    const onPage = new Set(
      allSections
        .flatMap((g) => g.rows)
        .slice(start, start + VM_TABLE_PAGE_SIZE)
    )
    return allSections
      .map((g) => ({ ...g, pageRows: g.rows.filter((r) => onPage.has(r)) }))
      .filter((g) => g.pageRows.length)
  }, [allSections, pages, currentPage])
  const pageKey = sections
    .flatMap((g) => g.pageRows.map((r) => r.vm.id))
    .join('\n')
  useEffect(() => {
    onPageIds?.(pageKey ? pageKey.split('\n') : [])
  }, [onPageIds, pageKey])

  const onSort = (key: SortKey, additive: boolean) => {
    const next = nextColSort(sort, key, additive)
    setSort(next)
    onSortChange?.(next)
  }

  const measureFirstCol = () => {
    const raw = firstColHeaderRef.current?.getBoundingClientRect().width
    if (raw && Number.isFinite(raw) && raw > 0) {
      return raw / (zoom / 100)
    }
    return firstColWidth ?? FIRST_COL_DEFAULT_MIN
  }

  const startColDrag = (
    e: ReactPointerEvent<HTMLDivElement>,
    startWidth: number,
    applyWidth: (next: number) => void
  ) => {
    e.preventDefault()
    e.stopPropagation()
    dragCleanupRef.current?.()
    const startX = e.clientX
    const scale = zoom / 100 || 1
    setResizing(true)
    e.currentTarget.setPointerCapture?.(e.pointerId)
    const onMove = (ev: PointerEvent) =>
      applyWidth(startWidth + (ev.clientX - startX) / scale)
    const finish = () => {
      setResizing(false)
      window.removeEventListener('pointermove', onMove)
      window.removeEventListener('pointerup', finish)
      window.removeEventListener('pointercancel', finish)
      dragCleanupRef.current = null
    }
    window.addEventListener('pointermove', onMove)
    window.addEventListener('pointerup', finish)
    window.addEventListener('pointercancel', finish)
    dragCleanupRef.current = finish
  }

  const onResizePointerDown = (e: ReactPointerEvent<HTMLDivElement>) =>
    startColDrag(e, measureFirstCol(), (w) =>
      setFirstColWidth(clampFirstColWidth(w))
    )

  const onResizeKeyDown = (e: KeyboardEvent<HTMLDivElement>) => {
    const result = nextFirstColWidthForKey(
      e.key,
      firstColWidth,
      measureFirstCol()
    )
    if (!result.handled) return
    e.preventDefault()
    e.stopPropagation()
    setFirstColWidth(result.next)
  }

  /** 可移动列的拖拽/键盘调宽：与首列共用一套 dragCleanup 生命周期。 */
  const onDataColResizePointerDown = (
    key: string,
    e: ReactPointerEvent<HTMLDivElement>
  ) => {
    const headerCell = (e.currentTarget as HTMLElement).closest(
      '[role="columnheader"]'
    ) as HTMLElement | null
    const rawWidth = headerCell?.getBoundingClientRect().width ?? 0
    const startWidth =
      dataColWidths[key] ??
      (rawWidth > 0 ? rawWidth / (zoom / 100) : DATA_COL_MIN_WIDTH)
    startColDrag(e, startWidth, (w) =>
      setDataColWidth(key, clampDataColWidth(w))
    )
  }

  const onDataColResizeKeyDown = (
    key: string,
    e: KeyboardEvent<HTMLDivElement>
  ) => {
    const headerCell = (e.currentTarget as HTMLElement).closest(
      '[role="columnheader"]'
    ) as HTMLElement | null
    const rawWidth = headerCell?.getBoundingClientRect().width ?? 0
    const result = nextDataColWidthForKey(
      e.key,
      dataColWidths[key] ?? null,
      rawWidth > 0 ? rawWidth / (zoom / 100) : DATA_COL_MIN_WIDTH
    )
    if (!result.handled) return
    e.preventDefault()
    e.stopPropagation()
    setDataColWidth(key, result.next)
  }

  const expandedRef = useRef(expanded)
  expandedRef.current = expanded
  const onToggleSelect = selection?.onToggle
  const openDetail = actions.openDetail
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
  const runRowAction = useCallback(
    (e: { shiftKey?: boolean }, vm: Vm) => {
      if (String(globalThis.getSelection?.() ?? '')) return
      if (onToggleSelect) {
        onToggleSelect(vm.id, Boolean(e.shiftKey))
        return
      }
      toggle(vm.id)
    },
    [onToggleSelect, toggle]
  )
  const onRowClick = useCallback(
    (e: MouseEvent<HTMLElement>, vm: Vm) => {
      if ((e.target as HTMLElement).closest(ROW_INTERACTIVE)) return
      runRowAction(e, vm)
    },
    [runRowAction]
  )
  const onRowKeyDown = useCallback(
    (e: KeyboardEvent<HTMLElement>, vm: Vm) => {
      const target = e.target as HTMLElement
      if (
        target.closest(
          '[role="menu"],[role="dialog"],[role="alertdialog"],[role="listbox"]'
        )
      ) {
        return
      }
      if (e.key === 'Escape' && expandedRef.current.has(vm.id)) {
        e.preventDefault()
        setOpen(vm.id, false)
        e.currentTarget
          .querySelector<HTMLElement>('[data-vm-row-trigger]')
          ?.focus()
        return
      }
      if (
        (e.key === 'ArrowDown' || e.key === 'ArrowUp') &&
        target.hasAttribute('data-vm-row-trigger')
      ) {
        const list = [
          ...(e.currentTarget
            .closest('[role="table"]')
            ?.querySelectorAll<HTMLElement>('[data-vm-row-trigger]') ?? []),
        ]
        const idx = list.indexOf(target)
        const next =
          idx >= 0 ? list[idx + (e.key === 'ArrowDown' ? 1 : -1)] : undefined
        if (next) {
          e.preventDefault()
          next.focus()
        }
      }
    },
    [setOpen]
  )

  const [coarse, setCoarse] = useState(false)
  useEffect(() => {
    const mq = window.matchMedia?.('(pointer: coarse)')
    if (!mq) return
    const sync = () => setCoarse(mq.matches)
    sync()
    mq.addEventListener?.('change', sync)
    return () => mq.removeEventListener?.('change', sync)
  }, [])

  const detailLeft = selection
    ? 'left-[34px] pointer-coarse:left-[44px]'
    : 'left-0'
  const firstLeft = selection
    ? 'left-[68px] pointer-coarse:left-[88px]'
    : 'left-[34px] pointer-coarse:left-[44px]'
  const stickyLeft = 'sticky z-[2] bg-[var(--row-bg)]'
  // 账号、出口单独成列只在「次要信息常显」时；不常显时不占槽位格宽度。
  const accountCol = pinSec
  const settingCols = useMemo(
    () =>
      visibleColOrder(colOrder, accountCol).map((id) =>
        COLS.find((c) => c.id === id)!
      ),
    [colOrder, accountCol]
  )
  const shownOrder = useMemo(
    () => colOrder.filter((id) => !hiddenCols.includes(id)),
    [colOrder, hiddenCols]
  )
  const visibleCols = useMemo(
    () => settingCols.filter((c) => !hiddenCols.includes(c.id)),
    [settingCols, hiddenCols]
  )
  const flatItems = useMemo(() => {
    const out: Array<
      | {
          kind: 'group'
          key: string
          sec: (typeof sections)[number]
          isCol: boolean
        }
      | { kind: 'row'; key: string; row: RowData }
    > = []
    for (const sec of sections) {
      const isCol = sec.head && collapsed.has(sec.key as VmZone)
      if (sec.head) {
        out.push({ kind: 'group', key: `group-${sec.key}`, sec, isCol })
      }
      if (!isCol) {
        for (const r of sec.pageRows) {
          out.push({ kind: 'row', key: r.vm.id, row: r })
        }
      }
    }
    return out
  }, [sections, collapsed])
  const tableRef = useRef<HTMLDivElement | null>(null)
  const shouldVirtualize = flatItems.length > LIST_VIRTUALIZE_THRESHOLD
  const scrollMargin = useElementScrollMargin(tableRef, shouldVirtualize)
  const rowBaseHeight = coarse ? 48 : isOps ? 32 : 38
  const zoomScale = zoom / 100 || 1
  const rowVirtualizer = useWindowVirtualizer({
    enabled: shouldVirtualize,
    count: shouldVirtualize ? flatItems.length : 0,
    estimateSize: (index) => {
      const item = flatItems[index]
      if (!item) return rowBaseHeight * zoomScale
      if (item.kind === 'group') return 33 * zoomScale
      return (expanded.has(item.row.vm.id) ? 340 : rowBaseHeight) * zoomScale
    },
    measureElement: (el) => {
      const rectHeight = el.getBoundingClientRect().height
      if (rectHeight > 0) return Math.round(rectHeight)
      return Math.round((el as HTMLElement).offsetHeight * zoomScale)
    },
    getItemKey: (index) => flatItems[index]?.key ?? index,
    overscan: 8,
    scrollMargin,
    initialRect: DEFAULT_VIRTUAL_WINDOW_RECT,
  })
  const rowVirtualizerRef = useRef(rowVirtualizer)
  rowVirtualizerRef.current = rowVirtualizer
  useEffect(() => {
    if (shouldVirtualize) {
      rowVirtualizerRef.current.measure()
    }
  }, [shouldVirtualize, zoomScale])
  const virtualItems = shouldVirtualize ? rowVirtualizer.getVirtualItems() : []
  const topPad =
    shouldVirtualize && virtualItems.length > 0
      ? Math.max(0, virtualItems[0].start - scrollMargin)
      : 0
  const bottomPad =
    shouldVirtualize && virtualItems.length > 0
      ? Math.max(
          0,
          rowVirtualizer.getTotalSize() -
            (virtualItems[virtualItems.length - 1].end - scrollMargin)
        )
      : 0
  // spacer 位于带 CSS `zoom: zoomScale` 的表格容器内，按 `zoomScale` 反除避免二次缩放。
  const topSpacerHeight = topPad / zoomScale
  const bottomSpacerHeight = bottomPad / zoomScale
  const gridTemplate = buildVmTableGridTemplate(
    Boolean(selection),
    firstColWidth,
    dataColWidths,
    accountCol,
    shownOrder,
    isMobile,
    coarse
  )
  const tableMinWidth = buildVmTableMinWidth(
    Boolean(selection),
    firstColWidth,
    dataColWidths,
    accountCol,
    shownOrder,
    isMobile
  )
  const allRowIds = sections.flatMap((g) => g.pageRows.map((r) => r.vm.id))
  const selectedRowCount = selection
    ? allRowIds.filter((id) => selection.selectedIds.has(id)).length
    : 0
  const allSelected =
    allRowIds.length > 0 && selectedRowCount === allRowIds.length
  const someSelected = selectedRowCount > 0 && !allSelected
  const customWidth = !isMobile && firstColWidth != null

  return (
    <div className='space-y-2'>
      {hideSummary ? null : (
        <SummaryBar a={total} showSlotCode={showSlotCode} ops={isOps} />
      )}
      <div className='flex flex-wrap items-center justify-end gap-1.5'>
        {customWidth ? (
          <Button
            type='button'
            size='sm'
            variant='outline'
            className='h-7 gap-1 px-2 text-xs'
            title={`当前首列宽 ${firstColWidth}px，点击恢复完整显示`}
            onClick={() => setFirstColWidth(null)}
          >
            <RotateCcw className='size-3.5' />
            还原首列宽度
          </Button>
        ) : null}
        {!isDefaultColOrder(colOrder) ||
        hiddenCols.length > 0 ||
        Object.keys(dataColWidths).length > 0 ? (
          <Button
            type='button'
            size='sm'
            variant='outline'
            className='h-7 gap-1 px-2 text-xs'
            onClick={() => {
              setColOrder([...DEFAULT_COL_ORDER])
              setHiddenCols([])
              resetDataColWidths()
            }}
          >
            <RotateCcw className='size-3.5' />
            还原列布局
          </Button>
        ) : null}
        <VmColumnSettings
          columns={settingCols}
          order={colOrder}
          hidden={hiddenCols}
          onOrderChange={setColOrder}
          onHiddenChange={setHiddenCols}
        />
        <ToggleBtn
          on={grouped}
          icon={Layers}
          onClick={() => setGrouped(!grouped)}
        >
          按状态分组
        </ToggleBtn>
        <ToggleBtn on={pinSec} icon={Eye} onClick={() => setPinSec(!pinSec)}>
          次要信息常显
        </ToggleBtn>
        {isOps ? (
          <>
            <Button
              type='button'
              size='sm'
              variant='outline'
              className='h-7 gap-1 px-2 text-xs'
              disabled={rows.length === 0}
              onClick={() => setExpanded(new Set(rows.map((r) => r.vm.id)))}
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
          </>
        ) : null}
      </div>
      <div
        ref={tableRef}
        data-vm-table
        data-virtualized={shouldVirtualize ? 'true' : undefined}
        data-vm-theme={theme}
        data-pin={pinSec}
        data-first-col-mode={
          isMobile ? 'mobile' : customWidth ? 'custom' : 'auto'
        }
        className={cn(
          'group/tbl overflow-x-auto overscroll-y-auto border bg-card text-[12.5px]',
          isOps ? 'rounded-[6px] border-border' : 'rounded-lg border-border/60'
        )}
      >
        <div
          className='grid'
          role='table'
          aria-label='槽位列表'
          style={{
            gridTemplateColumns: gridTemplate,
            // 按内容定宽、不截断；放不下时整表横向滚动（槽位列固定在左边）。
            width: 'max-content',
            minWidth: `max(100%, ${tableMinWidth}px)`,
            ...(zoom === 100 ? {} : { zoom: zoom / 100 }),
          }}
        >
          <div
            role='row'
            className={cn(
              'sticky top-0 z-[6] col-span-full grid h-8 grid-cols-subgrid border-b text-[11.5px] text-muted-foreground',
              isOps
                ? 'bg-[color:var(--ops-head-bg)] [--row-bg:var(--ops-head-bg)]'
                : 'bg-muted/40 [--row-bg:var(--card)]'
            )}
          >
            {selection ? (
              <div
                role='columnheader'
                className={cn(
                  stickyLeft,
                  'left-0 flex items-center justify-center'
                )}
              >
                <Checkbox
                  aria-label={pages > 1 ? '全选本页槽位' : '全选当前列表槽位'}
                  className='data-[state=indeterminate]:border-primary data-[state=indeterminate]:bg-primary/20 data-[state=indeterminate]:text-primary'
                  checked={
                    allSelected ? true : someSelected ? 'indeterminate' : false
                  }
                  disabled={allRowIds.length === 0}
                  onCheckedChange={() =>
                    selection.onToggleMany?.(allRowIds, !allSelected)
                  }
                />
              </div>
            ) : null}
            <div role='columnheader' className={cn(stickyLeft, detailLeft)}>
              <span className='sr-only'>详情页</span>
            </div>
            <div
              ref={firstColHeaderRef}
              role='columnheader'
              className={cn(
                stickyLeft,
                firstLeft,
                'flex items-center justify-between border-r border-[color:var(--hairline)]',
                isMobile ? 'px-1.5' : 'pr-3 pl-2'
              )}
            >
              <span className='truncate'>槽位</span>
              {!isMobile ? (
                <ColResizer
                  id='first'
                  width={firstColWidth ?? undefined}
                  resizing={resizing}
                  min={FIRST_COL_MIN_WIDTH}
                  max={FIRST_COL_MAX_WIDTH}
                  valueNow={firstColWidth ?? FIRST_COL_DEFAULT_MIN}
                  label='拖拽调整首列宽度，双击或按 Home 键恢复完整显示'
                  title='拖拽调整首列宽度；双击或按 Home 恢复完整显示'
                  activeBar={customWidth}
                  onPointerDown={onResizePointerDown}
                  onReset={() => setFirstColWidth(null)}
                  onKeyDown={onResizeKeyDown}
                />
              ) : null}
            </div>
            {visibleCols.map((c) => {
              const sortIndex = sort.findIndex((s) => s.key === c.sort)
              const active = sort[sortIndex]
              const headerLabel =
                c.id === 'sched' && total.gemini > 0
                  ? colCtx.pureGemini
                    ? 'Gemini 状态'
                    : '调度 · 优先级 / Gemini 状态'
                  : c.id === 'fable' && total.gemini > 0
                    ? colCtx.pureGemini
                      ? '模型'
                      : 'Fable / 模型'
                    : c.label
              return (
                <div
                  key={c.id}
                  role='columnheader'
                  data-col-id={c.id}
                  draggable
                  tabIndex={0}
                  aria-keyshortcuts='Alt+ArrowLeft Alt+ArrowRight'
                  title='拖动调整列顺序；Alt+←/→ 移动'
                  onDragStart={(e) => {
                    if (
                      (e.target as HTMLElement).closest('[data-col-resizer]')
                    ) {
                      e.preventDefault()
                      return
                    }
                    e.dataTransfer.setData('text/plain', c.id)
                    e.dataTransfer.effectAllowed = 'move'
                    setDraggingCol(c.id)
                  }}
                  onDragOver={(e) => {
                    if (!draggingCol || draggingCol === c.id) return
                    e.preventDefault()
                    e.dataTransfer.dropEffect = 'move'
                    const rect = e.currentTarget.getBoundingClientRect()
                    setColDrop({
                      id: c.id,
                      side:
                        e.clientX < rect.left + rect.width / 2
                          ? 'before'
                          : 'after',
                    })
                  }}
                  onDrop={(e) => {
                    e.preventDefault()
                    const from = e.dataTransfer.getData('text/plain')
                    if (draggingCol === from && colDrop?.id === c.id) {
                      setColOrder(moveCol(colOrder, from, c.id, colDrop.side))
                    }
                    setDraggingCol(null)
                    setColDrop(null)
                  }}
                  onDragEnd={() => {
                    setDraggingCol(null)
                    setColDrop(null)
                  }}
                  onKeyDown={(e) => {
                    if (
                      e.target !== e.currentTarget ||
                      !e.altKey ||
                      (e.key !== 'ArrowLeft' && e.key !== 'ArrowRight')
                    )
                      return
                    e.preventDefault()
                    const right = e.key === 'ArrowRight'
                    const neighbor =
                      visibleCols[visibleCols.indexOf(c) + (right ? 1 : -1)]
                    if (neighbor)
                      setColOrder(
                        moveCol(
                          colOrder,
                          c.id,
                          neighbor.id,
                          right ? 'after' : 'before'
                        )
                      )
                  }}
                  aria-sort={
                    // 读屏一次只认一列，报优先级最高的那列。
                    active && sortIndex === 0
                      ? active.dir > 0
                        ? 'ascending'
                        : 'descending'
                      : undefined
                  }
                  className={cn(
                    'relative flex min-w-0 items-center px-2 whitespace-nowrap',
                    c.num && 'justify-end',
                    active && 'font-semibold text-foreground'
                  )}
                >
                  {c.sort ? (
                    <button
                      type='button'
                      className='inline-flex items-center gap-0.5 rounded-sm hover:text-foreground focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-ring'
                      title='点击排序；按住 Shift 点击可叠加多列'
                      onClick={(e) => {
                        if (!draggingCol) onSort(c.sort!, e.shiftKey)
                      }}
                    >
                      {headerLabel}
                      {active ? (
                        active.dir > 0 ? (
                          <ArrowUp className='size-3' />
                        ) : (
                          <ArrowDown className='size-3' />
                        )
                      ) : null}
                      {active && sort.length > 1 ? (
                        <span className='font-mono text-[10px]'>
                          <span className='sr-only'>排序优先级</span>
                          {sortIndex + 1}
                        </span>
                      ) : null}
                    </button>
                  ) : (
                    headerLabel
                  )}
                  <ColResizer
                    id={c.id}
                    width={dataColWidths[c.id]}
                    resizing={resizing}
                    onPointerDown={(e) => onDataColResizePointerDown(c.id, e)}
                    onReset={() => setDataColWidth(c.id, null)}
                    onKeyDown={(e) => onDataColResizeKeyDown(c.id, e)}
                  />
                  {colDrop?.id === c.id ? (
                    <span
                      aria-hidden
                      className={cn(
                        'pointer-events-none absolute inset-y-0 z-[4] w-[2px] bg-primary',
                        colDrop.side === 'before' ? 'left-0' : 'right-0'
                      )}
                    />
                  ) : null}
                </div>
              )
            })}
            <div role='columnheader'>
              <span className='sr-only'>操作</span>
            </div>
          </div>
          {topSpacerHeight > 0 ? (
            <div
              aria-hidden='true'
              data-virtual-spacer='top'
              className='col-span-full'
              style={{ height: `${topSpacerHeight}px` }}
            />
          ) : null}
          {(shouldVirtualize
            ? virtualItems.map((vItem) => ({
                item: flatItems[vItem.index],
                virtualIndex: vItem.index,
              }))
            : flatItems.map((item) => ({
                item,
                virtualIndex: undefined,
              }))
          ).map(({ item, virtualIndex }) => {
            if (!item) return null
            if (item.kind === 'group') {
              const { sec, isCol } = item
              const pct = aggPct(sec.agg)
              return (
                <div
                  key={item.key}
                  ref={
                    shouldVirtualize ? rowVirtualizer.measureElement : undefined
                  }
                  data-index={virtualIndex}
                  role='row'
                  className={cn(
                    'col-span-full grid grid-cols-subgrid border-b',
                    isOps ? 'bg-[color:var(--ops-group-bg)]' : 'bg-muted/50'
                  )}
                >
                  <div
                    role='cell'
                    className='sticky left-0 col-span-full flex min-h-8 max-w-[calc(100vw-2rem)] flex-wrap items-center gap-x-3 gap-y-1 px-2.5 py-1 text-[11.5px] text-muted-foreground md:h-8 md:w-max md:max-w-none md:flex-nowrap md:gap-4 md:py-0 md:whitespace-nowrap'
                  >
                    <button
                      type='button'
                      aria-expanded={!isCol}
                      className='inline-flex items-center gap-1.5 rounded-sm font-semibold text-foreground focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-ring'
                      onClick={() => toggleGroup(sec.key as VmZone)}
                    >
                      <ChevronRight
                        className={cn(
                          'size-3 transition-transform motion-reduce:transition-none',
                          !isCol && 'rotate-90'
                        )}
                      />
                      {ZONES.find((z) => z.key === sec.key)?.label}
                      <span className='font-mono font-normal text-muted-foreground'>
                        {sec.rows.length} 台
                      </span>
                    </button>
                    <span>
                      成功率{' '}
                      <b className='font-mono text-foreground'>
                        {fmtHealthPct(pct)}
                      </b>
                    </span>
                    <span>
                      近 24h 请求{' '}
                      <b className='font-mono text-foreground'>
                        {fmtNum(sec.agg.req)}
                      </b>
                    </span>
                    <span>
                      全周期总消耗{' '}
                      <b className='font-mono text-foreground'>
                        {sec.agg.spend ? fmtUsd(sec.agg.spend, 2) : '—'}
                      </b>
                    </span>
                    <span
                      title={
                        sec.agg.unlimitedSeats > 0
                          ? sec.agg.cap > 0
                            ? `有上限实例 ${sec.agg.cappedUsed}/${sec.agg.cap} · ${sec.agg.unlimitedSeats} 台不限上限`
                            : `${sec.agg.unlimitedSeats} 台不限上限`
                          : undefined
                      }
                    >
                      会话占位{' '}
                      <b className='font-mono text-foreground'>
                        {sec.agg.unknownSeats ? '—' : sec.agg.used}/
                        {sec.agg.unlimitedSeats > 0 ? '不限' : sec.agg.cap}
                      </b>
                    </span>
                    {isCol ? (
                      <span className='text-[color:var(--text-tertiary)]'>
                        已折叠
                      </span>
                    ) : null}
                    {selection?.onToggleMany
                      ? (() => {
                          const secIds = sec.rows.map((r) => r.vm.id)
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
                </div>
              )
            }
            const r = item.row
            const vm = r.vm
            return (
              <VmTableRow
                key={vm.id}
                r={r}
                accounts={accounts}
                now={now}
                open={expanded.has(vm.id)}
                selected={selection?.selectedIds.has(vm.id) ?? false}
                selectable={Boolean(selection)}
                onToggleSelect={onToggleSelect}
                isOps={isOps}
                isMobile={isMobile}
                customWidth={customWidth}
                accountCol={accountCol}
                showSlotCode={showSlotCode}
                theme={theme}
                stickyLeft={stickyLeft}
                detailLeft={detailLeft}
                firstLeft={firstLeft}
                visibleCols={visibleCols}
                colCtx={colCtx}
                onRowClick={onRowClick}
                onRowKeyDown={onRowKeyDown}
                onRunRowAction={runRowAction}
                onToggleExpand={toggle}
                onOpenDetail={openDetail}
                virtualIndex={virtualIndex}
                measureElement={
                  shouldVirtualize ? rowVirtualizer.measureElement : undefined
                }
              />
            )
          })}
          {bottomSpacerHeight > 0 ? (
            <div
              aria-hidden='true'
              data-virtual-spacer='bottom'
              className='col-span-full'
              style={{ height: `${bottomSpacerHeight}px` }}
            />
          ) : null}
        </div>
      </div>
      {pages > 1 ? (
        <nav
          aria-label='槽位分页'
          className='flex items-center justify-end gap-2 text-xs text-muted-foreground tabular-nums'
        >
          <span aria-live='polite'>
            共 {rows.length} 个 · {currentPage} / {pages} 页
          </span>
          {(
            [
              ['上一页', currentPage - 1],
              ['下一页', currentPage + 1],
            ] as const
          ).map(([label, target]) => (
            <Button
              key={label}
              type='button'
              size='sm'
              variant='outline'
              disabled={target < 1 || target > pages}
              onClick={() => {
                onPageChange?.(target)
                tableRef.current?.scrollIntoView({ block: 'start' })
              }}
            >
              {label}
            </Button>
          ))}
        </nav>
      ) : null}
      {isOps ? (
        <p className='px-1 text-[11.5px] text-[color:var(--text-tertiary)]'>
          操作提示：
          <kbd className='rounded border border-border bg-card px-1 font-mono text-[10.5px]'>
            Enter
          </kbd>{' '}
          展开 / 收起，
          <kbd className='rounded border border-border bg-card px-1 font-mono text-[10.5px]'>
            Shift
          </kbd>
          +
          <kbd className='rounded border border-border bg-card px-1 font-mono text-[10.5px]'>
            Enter
          </kbd>{' '}
          详情页，
          <kbd className='rounded border border-border bg-card px-1 font-mono text-[10.5px]'>
            Esc
          </kbd>{' '}
          收起，
          <kbd className='rounded border border-border bg-card px-1 font-mono text-[10.5px]'>
            ↑
          </kbd>{' '}
          <kbd className='rounded border border-border bg-card px-1 font-mono text-[10.5px]'>
            ↓
          </kbd>{' '}
          换行。
        </p>
      ) : null}
    </div>
  )
}
