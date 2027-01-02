import {
  memo,
  useEffect,
  useMemo,
  useRef,
  useState,
  type CSSProperties,
  type KeyboardEvent,
  type PointerEvent as ReactPointerEvent,
  type ReactNode,
  type RefObject,
} from 'react'
import type { Vm } from '@/types/panel-vm'
import { ArrowDown, ArrowUp, ExternalLink, RotateCcw } from 'lucide-react'
import { credEndpointLabel, credEndpointOf } from '@/lib/cred-type'
import { expiresAtToMs, fmtResetClock } from '@/lib/fable-status'
import { fmtAgo, fmtNum, fmtUsd } from '@/lib/format'
import {
  geminiGoogleAccountBadge,
  geminiModelAvailability,
} from '@/lib/gemini-account-status'
import { resolveSubscriptionExpiry } from '@/lib/subscription-expiry'
import { cn } from '@/lib/utils'
import { fmtHealthPct, healthSummary } from '@/lib/vm-health'
import {
  isCodexVm,
  slotCodeOf,
  slotCustomName,
  slotDisplayTitle,
  slotListTip,
  slotProviderOrder,
  slotRawEmail,
  slotSeqOf,
} from '@/lib/vm-kind'
import {
  requestLimit,
  requestLimitNote,
  seatTitle,
  slotNodeLabel,
  vmManuallyOff,
  vmRequestingCount,
  vmSessionOccupancy,
} from '@/lib/vm-status'
import {
  fmtHitPct,
  vmCostLedger,
  vmLifetimeCostTooltip,
  vmTodayStats,
  vmWeekOutcome,
} from '@/lib/vm-usage'
import { useNow } from '@/hooks/use-now'
import {
  DEFAULT_VIRTUAL_WINDOW_RECT,
  LIST_VIRTUALIZE_THRESHOLD,
  useVirtualizer,
} from '@/hooks/use-virtualizer'
import { Button } from '@/components/ui/button'
import { Checkbox } from '@/components/ui/checkbox'
import { GeminiMockBadge, SupplierBadge } from '@/features/afo/supplier-badge'
import { usePanelCapabilities } from '@/features/auth/capabilities'
import type { GeminiComputerGeo } from '@/features/import/gemini-environments'
import {
  classifyGeoSource,
  formatGeminiGeoLocation,
} from '@/features/import/gemini-identity-section'
import { NodePoolBadges } from '@/features/pools/node-pool-badges'
import { ProxyChip } from '@/features/proxies/proxy-chip'
import { vmProxyTone } from '@/features/proxies/proxy-tone'
import { ActiveVmBadge } from './active-vm-badge'
import { AutoStopBadge } from './auto-stop-badge'
import {
  GeminiCreditsBadge,
  GeminiFamilyMiniStrip,
} from './gemini-account-quota'
import { HealthScopePills } from './health-status-badges'
import type { VmTableSort } from './list-view-state'
import {
  codexCreditSnapshot,
  hasCodexQuota,
  resetCreditsText,
} from './openai-credits'
import { OpenAiDegradationBadge } from './openai-degradation-badge'
import { degradationReason } from './openai-degradation-tooltip'
import { SchedulableSwitch, vmSchedulableProps } from './schedulable-switch'
import { SlotListLabel } from './slot-number'
import { SubscriptionExpiryBadge } from './subscription-expiry-badge'
import { PlatformMark, SlotCodeBadge } from './vm-account-identity'
import { VmActionMenu } from './vm-action-menu'
import { useVmActions } from './vm-actions-context'
import type { VmBatchSelection } from './vm-batch-selection'
import {
  allowedAction,
  degradationOnly,
  quotaLevel,
  quotaReading,
  quotaTip,
  shortWait,
  slotQuota,
  slotReason,
  weekTimeLeft,
  type QuotaReading,
  type SlotQuota,
} from './vm-brief-model'
import {
  CodexBalance,
  HealthPulse,
  KernelTag,
  LeftTrack,
  RATE_FG,
  StateMark,
  TierBadge,
  type OpenSlot,
} from './vm-brief-parts'
import { VmRentedMark } from './vm-owner-line'
import { useVmPerms } from './vm-perms'
import { VM_STATES, vmListState, vmWindows } from './vm-rack-model'
import { sortVms, useVmOrder, type VmOrder } from './vm-table'
import {
  buildVmTableGridTemplate,
  colLabel,
  DATA_COL_MAX_WIDTH,
  DATA_COL_MIN_WIDTH,
  FIRST_COL_DEFAULT_MIN,
  FIRST_COL_MAX_WIDTH,
  FIRST_COL_MIN_WIDTH,
  colAllowed,
  moveCol,
  nextDataColWidthForKey,
  nextFirstColWidthForKey,
  type TableColumns,
} from './vm-table-columns'

/** 点到这些元素时不算点了整行。 */
const ROW_INTERACTIVE =
  'button, a, input, select, textarea, label, [role="button"], [role="switch"], [role="checkbox"], [role="menuitem"], [data-row-stop]'

/** 表格每页行数；不足一页时不出现翻页条。 */
const VM_TABLE_PAGE_SIZE = 50
/** 行高固定，虚拟化不用逐行量。和 vm-editorial.css 里的 .ve-dt 一致。 */
const ROW_HEIGHT = 47

const NONE = <span className='ve-3'>—</span>

// ---------- 一行的数据 ----------

/** 一行需要的数字，排序与渲染共用。 */
type RowData = {
  vm: Vm
  health: number | null
  quota: SlotQuota
  /** 5H / 7D / Fable 以及 Codex 的自定义窗口，都是剩余口径。 */
  windows: QuotaReading[]
  today: ReturnType<typeof vmTodayStats>
  hasSeats: boolean
  seatsUsed: number | null
  seatsMax: number | null
  queue: number | null
  inflight: number | null
  spend: number
  tokens: number
  perReq: number | null
}

function rowData(vm: Vm, now: number): RowData {
  const [, d7, total] = vmCostLedger(vm)
  const week = vmWeekOutcome(vm)
  const occ = vmSessionOccupancy(vm)
  return {
    vm,
    health: healthSummary(vm.health_24h).pct,
    quota: slotQuota(vm, now),
    windows: vmWindows(vm, now).map(quotaReading),
    today: vmTodayStats(vm),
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

const leftOf = (key: string) => (r: RowData) =>
  r.quota.kind === 'text'
    ? null
    : (r.windows.find((w) => w.key === key)?.left ?? null)

const SORT_VALUE = {
  /** 先分厂牌再按序号，和「编号顺序」一致。 */
  code: (r: RowData) => {
    const seq = slotSeqOf(r.vm)
    return seq == null ? null : slotProviderOrder(r.vm) * 2 ** 31 + seq
  },
  name: (r: RowData) => slotDisplayTitle(r.vm).toLowerCase(),
  health: (r: RowData) => r.health,
  '5h': leftOf('5h'),
  '7d': leftOf('7d'),
  credits: ({ vm }: RowData) => {
    const credits = codexCreditSnapshot(vm)
    if (!hasCodexQuota(vm) || !credits) return null
    const { unlimited, balance, has_credits } = credits
    if (unlimited) return Infinity
    if (balance == null) return has_credits === false ? 0 : null
    const value = Number(balance)
    return Number.isFinite(value) ? value : null
  },
  resetCredits: ({ vm }: RowData) =>
    hasCodexQuota(vm) ? (vm.reset_credits?.available_count ?? null) : null,
  fable: (r: RowData) =>
    r.vm.gemini
      ? r.vm.gemini.models_discovered
        ? geminiModelAvailability(r.vm.gemini).availableCount
        : null
      : leftOf('fable')(r),
  today: (r: RowData) => r.today.req,
  seats: (r: RowData) =>
    !r.hasSeats || r.seatsUsed == null
      ? null
      : r.seatsUsed / (r.seatsMax || 1000),
  queue: (r: RowData) => r.queue,
  inflight: (r: RowData) => r.inflight,
  spend: (r: RowData) => r.spend,
  tokens: (r: RowData) => r.tokens,
  perReq: (r: RowData) => r.perReq,
  cache: (r: RowData) => r.today.hit,
  expiry: (r: RowData) => resolveSubscriptionExpiry(r.vm)?.ms ?? null,
} satisfies Record<string, (r: RowData) => number | string | null>

type SortKey = keyof typeof SORT_VALUE

const isSortKey = (key: string): key is SortKey =>
  Object.prototype.hasOwnProperty.call(SORT_VALUE, key)

/** 第一次点按升序的列：先看差的、快用完的、快到期的。其余先看大的。 */
const ASC_FIRST: ReadonlySet<string> = new Set([
  'code',
  'name',
  'health',
  '5h',
  '7d',
  'expiry',
])

/**
 * 点一次表头后的排序列：默认方向 → 反向 → 取消。
 * 普通点击只按这一列排；`additive`（按住 Shift）保留其他列，新列接在最后。
 */
export function nextColSort(
  sort: readonly VmTableSort[],
  key: string,
  additive: boolean
): VmTableSort[] {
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

function sortRows(rows: RowData[], sort: readonly VmTableSort[]): RowData[] {
  const by = sort.flatMap(({ key, dir }) =>
    isSortKey(key) ? [{ read: SORT_VALUE[key], dir }] : []
  )
  if (!by.length) return rows
  return rows
    .map((r) => ({
      r,
      v: by.map((s) => s.read(r)),
    }))
    .sort((a, b) => {
      for (const [n, { dir }] of by.entries()) {
        const x = a.v[n]
        const y = b.v[n]
        if (x === y) continue
        if (x == null || y == null) return x == null ? 1 : -1
        return x < y ? -dir : dir
      }
      return 0
    })
    .map((x) => x.r)
}

// ---------- 单元格 ----------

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
    vm.gemini?.account_health?.reason,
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

function IdentityCell({
  vm,
  showSlotCode,
  readOnly,
  onOpen,
}: {
  vm: Vm
  showSlotCode: boolean
  readOnly: boolean
  onOpen: OpenSlot
}) {
  const state = vmListState(vm)
  const code = slotCodeOf(vm)
  const custom = slotRawEmail(vm) ? slotCustomName(vm) : ''
  return (
    <>
      <StateMark state={state} />
      <span className='sr-only'>{VM_STATES[state].label}</span>
      {showSlotCode ? (
        <span className='code'>
          {code ? <SlotCodeBadge code={code} /> : null}
        </span>
      ) : null}
      <PlatformMark vm={vm} />
      <div className='min-w-0'>
        <button
          type='button'
          data-vm-open={vm.id}
          className='em ve-ell'
          title={slotListTip(vm)}
          onClick={() => onOpen(vm)}
        >
          <SlotListLabel vm={vm} />
        </button>
        <div className='sub'>
          <TierBadge vm={vm} />
          <span className='shrink-0'>
            {credEndpointLabel(
              !vm.gemini
                ? credEndpointOf(vm)
                : vm.gemini.auth_method === 'api_key'
                  ? 'api'
                  : vm.has_token
                    ? 'oauth'
                    : 'none'
            )}
          </span>
          <ActiveVmBadge vm={vm} />
          {readOnly ? null : <GeminiMockBadge vm={vm} compact />}
          <VmRentedMark vm={vm} />
          {custom ? <span className='ve-ell'>{custom}</span> : null}
        </div>
      </div>
    </>
  )
}

/** 实例：运行方式、内核、所在机器。默认不显示。 */
function InstanceCell({ vm }: { vm: Vm }) {
  const crag = (vm.resolved_dataplane ?? vm.dataplane) === 'crag'
  const type = (vm.runtime as { type?: unknown } | undefined)?.type
  const { revealNode } = usePanelCapabilities()
  const node = slotNodeLabel(vm, revealNode)
  return (
    <div className='min-w-0'>
      <div>
        {vm.gemini || vm.runtime_type === 'host' || type === 'host'
          ? '宿主机'
          : vm.runtime_type === 'kvm'
            ? 'kvm'
            : 'vm'}
        {vm.gemini ? null : (
          <span title='当前内核'> · {crag ? 'crag' : '默认内核'}</span>
        )}
      </div>
      <div className='sub' title={node}>
        <span className='ve-ell'>{node}</span>
      </div>
    </div>
  )
}

function ExitCell({ vm }: { vm: Vm }) {
  const { perms } = useVmActions()
  const egress = vm.gemini?.proxy_id ? vm.gemini.computer_profile?.egress : null
  const geo = egress?.geo ?? null
  const chip = formatGeminiGeoChip(geo)
  const source = classifyGeoSource(geo?.source)
  const ip = vm.gemini
    ? String(egress?.request_ip_address || egress?.bound_ip || '').trim()
    : vm.proxy?.geo?.error
      ? ''
      : vm.proxy?.geo?.ip?.trim()
  return (
    <div className='min-w-0'>
      <ProxyChip
        vm={vm}
        perms={perms}
        // 通畅是常态，不铺底色；有问题的才显眼。
        className={cn(
          'max-w-[190px]',
          vmProxyTone(vm) === 'ok' && 'bg-transparent p-0 text-foreground'
        )}
      />
      <div className='sub'>
        {ip ? <span className='font-mono'>{ip}</span> : null}
        {chip ? (
          <span
            title={[
              formatGeminiGeoLocation(geo),
              source ? `来源：${source.label}` : null,
            ]
              .filter(Boolean)
              .join(' · ')}
          >
            {chip}
          </span>
        ) : null}
      </div>
    </div>
  )
}

function PriorityText({ vm }: { vm: Vm }) {
  const level = Number(vm.schedule_level)
  if (!Number.isInteger(level) || level < 1 || level > 10) {
    return <span title='没有调度优先级'>P—</span>
  }
  const savedManual = Number(vm.schedule_level_manual)
  const hasSavedManual =
    Number.isInteger(savedManual) && savedManual >= 1 && savedManual <= 10
  if (vm.schedule_level_mode === 'fixed' && hasSavedManual) {
    const text = `已设 P${savedManual}，降智期间按 1`
    return (
      <span title={text}>
        <b>P1</b> <small>{text}</small>
      </span>
    )
  }
  const mode =
    vm.schedule_level_mode === 'fixed'
      ? '降智固定'
      : vm.schedule_level_mode === 'manual'
        ? '手动'
        : '自动'
  return (
    <span title={`${mode} · 有效值 ${level}（1–10，数字越大越优先）`}>
      <b>P{level}</b> <small>{mode}</small>
    </span>
  )
}

/** 一行状态原因，颜色跟着状态走。 */
function ReasonText({ vm, text }: { vm: Vm; text: string | null }) {
  return (
    <span
      data-secondary-status=''
      data-state={vmListState(vm)}
      data-manual={vmManuallyOff(vm) ? '' : undefined}
      className='ve-reason ve-ell max-w-[200px]'
      title={text ?? undefined}
    >
      {text}
    </span>
  )
}

/** 健康诊断的提醒。 */
function SlotHealth({ vm, now }: { vm: Vm; now: number }) {
  const actions = useVmActions()
  const perms = useVmPerms(actions.perms)
  const readOnly = actions.readOnly === true
  return (
    <HealthScopePills
      vm={vm}
      now={now}
      compact
      canRecover={!readOnly && (perms.power || perms.admin)}
      canUnban={!readOnly && perms.admin}
    />
  )
}

/** 自动关机的倒计时或结果。 */
function SlotAutoStop({ vm }: { vm: Vm }) {
  const actions = useVmActions()
  const perms = useVmPerms(actions.perms)
  return (
    <AutoStopBadge
      vmId={vm.id}
      isGemini={Boolean(vm.gemini)}
      autoStop={vm.auto_stop}
      canCancel={actions.readOnly !== true && (perms.power || perms.admin)}
      compact
    />
  )
}

function fullReason(vm: Vm, now: number): string | null {
  const base = slotReason(vm, now)
  return vmListState(vm) === 'unavailable' &&
    !vmManuallyOff(vm) &&
    !vm.gemini?.account_health
    ? unavailableReasonDetail(vm, base)
    : base
}

/** 开关、优先级和推理内核。OpenAI 的提醒和原因都在「模型降级」列，这里不重复。 */
function SchedCell({ vm, now }: { vm: Vm; now: number }) {
  const readOnly = useVmActions().readOnly === true
  const codex = isCodexVm(vm)
  const google = vm.gemini ? geminiGoogleAccountBadge(vm.gemini) : null
  return (
    <>
      <SchedulableSwitch {...vmSchedulableProps(vm)} readOnly={readOnly} />
      <div className='min-w-0'>
        <div className='flex items-center gap-1.5'>
          <PriorityText vm={vm} />
          <KernelTag vm={vm} />
          {codex ? null : (
            <>
              <SlotHealth vm={vm} now={now} />
              <SlotAutoStop vm={vm} />
            </>
          )}
        </div>
        <div className='sub'>
          {codex ? null : <ReasonText vm={vm} text={fullReason(vm, now)} />}
          {!readOnly && google?.url && google.urlLabel ? (
            <a
              href={google.url}
              target='_blank'
              rel='noopener noreferrer'
              title={google.title}
              data-google-account-badge={google.kind}
              className='inline-flex shrink-0 items-center gap-0.5 text-foreground underline underline-offset-2'
            >
              {google.urlLabel}
              <ExternalLink className='size-3' aria-hidden />
            </a>
          ) : null}
        </div>
      </div>
    </>
  )
}

function HealthCell({ vm }: { vm: Vm }) {
  const h = healthSummary(vm.health_24h)
  if (!h.req) return <span className='ve-3'>24h 无请求</span>
  return (
    <>
      <div
        role='img'
        aria-label='近 24 小时请求健康时间线'
        className='w-28 shrink-0'
      >
        <HealthPulse raw={vm.health_24h} height={18} />
      </div>
      <b
        className={cn('ms-auto', RATE_FG[h.tone])}
        title={`近 24h 成功 ${fmtNum(h.ok)} / 总数 ${fmtNum(h.req)}`}
      >
        {fmtHealthPct(h.pct)}
      </b>
    </>
  )
}

const QUOTA_TEXT: Record<
  Extract<SlotQuota, { kind: 'text' }>['reason'],
  string
> = {
  dead: '不可读',
  vacant: '无凭证',
  metered: '按量计费',
  unknown: '额度未知',
}

/** 一个窗口的剩余额度。没有可信读数时写原因，不画进度条。 */
function QuotaCell({
  r,
  window,
  now,
}: {
  r: RowData
  window: '5h' | '7d' | 'fable'
  now: number
}) {
  if (r.quota.kind === 'text') {
    return (
      <span className='ve-3' title={`${r.quota.title}：${r.quota.detail}`}>
        {QUOTA_TEXT[r.quota.reason]}
      </span>
    )
  }
  let item = r.windows.find((w) => w.key === window)
  if (!item && window !== 'fable') {
    if (r.quota.weeklyOnly) {
      return (
        <span className='ve-3' title='这个账号只有 7D 窗口'>
          仅周额度
        </span>
      )
    }
    // Codex 的自定义周期（如 24h）没有自己的列，按顺序借用 5H、7D 两列并写明周期。
    const custom = r.windows.filter(
      (w) => !['5h', '7d', 'fable'].includes(w.key)
    )
    const borrowed = r.windows.some((w) => w.key === '5h') ? 0 : 1
    item = custom[window === '5h' ? 0 : borrowed]
  }
  if (!item) {
    return (
      <span className='ve-3' title='这个档位没有这项额度'>
        —
      </span>
    )
  }
  const { left, note, reset } = item
  const wait =
    left != null && expiresAtToMs(reset) > now ? shortWait(reset, now) : null
  return (
    <div className='ve-mt' title={quotaTip(item, now) ?? note ?? undefined}>
      <div className='a'>
        {left == null ? (
          <span>{note}</span>
        ) : (
          <b data-level={quotaLevel(left)}>{Math.round(left)}%</b>
        )}
        <span>{item.key === window ? wait : item.label}</span>
      </div>
      <LeftTrack
        left={left}
        week={item.key === '7d'}
        timeLeft={item.key === '7d' ? weekTimeLeft(reset, now) : null}
      />
    </div>
  )
}

/**
 * OpenAI 的所有提醒都在这一列：上面是降级、诊断和停调标记，下面写原因。
 * 第二行只写一样：原因、自动关机倒计时或检测时间，免得把 7D 列挤到操作列底下。
 * 检测时间在徽章的悬停提示里一直有。
 */
function DegradationCell({ vm, now }: { vm: Vm; now: number }) {
  const deg = vm.openai_degradation ?? null
  const state = vmListState(vm)
  const base = fullReason(vm, now)
  // 只因降级受限、或者一切正常时，槽位原因没有新信息。
  const known =
    !vm.warmup &&
    (state === 'normal'
      ? base === '正常'
      : state === 'restricted' && degradationOnly(vm))
  const reason = [known ? null : base, degradationReason(deg)]
    .filter(Boolean)
    .join(' · ')
  const stopping =
    vm.auto_stop?.state === 'pending' || vm.auto_stop?.state === 'completed'
  const checked = deg?.last_probe_at
    ? `${fmtAgo(deg.last_probe_at, now)}检测`
    : '尚未检测'
  return (
    <div className='min-w-0'>
      <div className='flex items-center gap-1.5'>
        <OpenAiDegradationBadge vm={vm} compact />
        <SlotHealth vm={vm} now={now} />
        {reason ? <SlotAutoStop vm={vm} /> : null}
      </div>
      <div className='sub'>
        {reason ? (
          <ReasonText vm={vm} text={reason} />
        ) : stopping ? (
          <SlotAutoStop vm={vm} />
        ) : (
          <span>{checked}</span>
        )}
      </div>
    </div>
  )
}

/** Gemini 各模型系列的剩余额度，下面一行是可用模型数和 AI 积分。 */
function GeminiModelsCell({ r, now }: { r: RowData; now: number }) {
  const { vm, quota } = r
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
  // 主文写了额度不可信（快照过期、未知等），悬停提示也不给旧余量和旧重置时间。
  const untrusted =
    quota.kind === 'text' || env.quota_status?.snapshot_state === 'unknown'
  const models = untrusted
    ? availability.models.map((m) => ({
        ...m,
        remainingFraction: null,
        resetAt: null,
      }))
    : availability.models
  const modelDetailLines =
    discovered &&
    count > 0 &&
    models.some((m) => m.exhausted || m.remainingFraction != null || m.resetAt)
      ? models.map((m) => {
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
    <div className='min-w-0' title={titleLines.join('\n')}>
      {quota.kind === 'text' ? (
        <span className='ve-3' title={`${quota.title}：${quota.detail}`}>
          {quota.reason === 'unknown' ? quota.detail : QUOTA_TEXT[quota.reason]}
        </span>
      ) : (
        <GeminiFamilyMiniStrip vm={vm} now={now} />
      )}
      <div className='sub'>
        <span
          className={cn(
            discovered &&
              exhaustedCount > 0 &&
              (availableCount
                ? 'text-[color:var(--status-warn)]'
                : 'text-[color:var(--status-bad)]')
          )}
        >
          {!discovered
            ? '模型待拉取'
            : exhaustedCount > 0
              ? `可用 ${availableCount}/${count} 模型`
              : `${count} 模型`}
        </span>
        <GeminiCreditsBadge vm={vm} compact />
      </div>
    </div>
  )
}

function PlatformCell({ r, now }: { r: RowData; now: number }) {
  if (r.vm.gemini) return <GeminiModelsCell r={r} now={now} />
  if (isCodexVm(r.vm)) return <DegradationCell vm={r.vm} now={now} />
  return <QuotaCell r={r} window='fable' now={now} />
}

function ExpiryCell({ vm, now }: { vm: Vm; now: number }) {
  const actions = useVmActions()
  const info = resolveSubscriptionExpiry(vm, now)
  if (!info) return NONE
  return (
    <div>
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
      <div className='sub'>{info.dateText}</div>
    </div>
  )
}

function SupplierCell({ vm }: { vm: Vm }) {
  const actions = useVmActions()
  return (
    <div className='min-w-0'>
      <SupplierBadge
        vm={vm}
        compact
        showUntagged
        onClick={
          actions.openSupplierTag
            ? () => actions.openSupplierTag?.(vm)
            : undefined
        }
      />
      {vm.pools?.length ? (
        <div className='sub'>
          <NodePoolBadges pools={vm.pools} maxVisible={1} compact />
        </div>
      ) : null}
    </div>
  )
}

const OVERFLOW_LIMIT_TEXT = {
  kernel_capacity: '本机内核放不下',
  kernel_not_reloaded: '内核重载后生效',
  kernel_pressure: '内核内存紧张，暂时减少',
}

function overflowShortfall(vm: Vm): string {
  const v = vm.gemini ?? vm
  if (!v.sticky_overflow_limit) return ''
  const why =
    vm.gemini && v.sticky_overflow_limit === 'kernel_not_reloaded'
      ? '宿主未更新或上限未应用'
      : OVERFLOW_LIMIT_TEXT[v.sticky_overflow_limit]
  return `老会话可超出 ${v.sticky_overflow_usable ?? 0}/${v.sticky_overflow ?? 0}，${why}`
}

/** 请求中 / 现在的上限。上限变化时格子里直接能看到，差在哪里写在悬停提示里。 */
function InflightCell({ vm, inflight }: { vm: Vm; inflight: number }) {
  const max = requestLimit(vm) || '不限'
  const title = [
    `当前执行中请求 ${inflight}/${max}`,
    requestLimitNote(vm.gemini ?? vm),
    overflowShortfall(vm),
  ]
    .filter(Boolean)
    .join('；')
  return (
    <span title={title}>
      {inflight}/{max}
    </span>
  )
}

const zero = (n: number) => (n ? fmtNum(n) : <span className='ve-3'>0</span>)

type Col = {
  num?: boolean
  cell: (r: RowData, now: number) => ReactNode
}

const COLS: Record<string, Col> = {
  account: { cell: (r) => <InstanceCell vm={r.vm} /> },
  exit: { cell: (r) => <ExitCell vm={r.vm} /> },
  sched: { cell: (r, now) => <SchedCell vm={r.vm} now={now} /> },
  health: { cell: (r) => <HealthCell vm={r.vm} /> },
  '5h': { cell: (r, now) => <QuotaCell r={r} window='5h' now={now} /> },
  '7d': { cell: (r, now) => <QuotaCell r={r} window='7d' now={now} /> },
  credits: {
    num: true,
    cell: ({ vm }, now) =>
      hasCodexQuota(vm) ? (
        <div className='flex flex-col text-xs tabular-nums'>
          <CodexBalance vm={vm} now={now} />
        </div>
      ) : (
        NONE
      ),
  },
  resetCredits: {
    num: true,
    cell: ({ vm }) => (hasCodexQuota(vm) ? resetCreditsText(vm) : NONE),
  },
  fable: { cell: (r, now) => <PlatformCell r={r} now={now} /> },
  today: {
    num: true,
    cell: (r) => (
      <div title='北京时间'>
        {zero(r.today.req)}
        <div className='sub'>{fmtUsd(r.today.today, 2)}</div>
      </div>
    ),
  },
  seats: {
    num: true,
    cell: (r) =>
      !r.hasSeats ? (
        NONE
      ) : (
        <span
          className={cn(
            r.seatsUsed != null &&
              r.seatsMax != null &&
              r.seatsMax > 0 &&
              r.seatsUsed >= r.seatsMax &&
              'font-semibold text-[color:var(--status-warn)]'
          )}
          title={seatTitle(r.vm)}
        >
          {r.seatsUsed ?? '—'}/{r.seatsMax ?? '不限'}
        </span>
      ),
  },
  queue: {
    num: true,
    cell: (r) =>
      r.queue == null ? (
        <span className='ve-3' title='未上报排队数'>
          —
        </span>
      ) : r.queue ? (
        <b className='text-[color:var(--status-warn)]'>{r.queue}</b>
      ) : (
        zero(0)
      ),
  },
  inflight: {
    num: true,
    cell: (r) =>
      r.inflight == null ? (
        NONE
      ) : (
        <InflightCell vm={r.vm} inflight={r.inflight} />
      ),
  },
  spend: {
    num: true,
    cell: (r) => (
      <b title={vmLifetimeCostTooltip(r.vm)}>{fmtUsd(r.spend, 2)}</b>
    ),
  },
  tokens: { num: true, cell: (r) => (r.tokens ? fmtNum(r.tokens) : NONE) },
  perReq: {
    num: true,
    cell: (r) => (r.perReq == null ? NONE : `$${r.perReq.toFixed(3)}`),
  },
  cache: { num: true, cell: (r) => fmtHitPct(r.today.hit) },
  expiry: { cell: (r, now) => <ExpiryCell vm={r.vm} now={now} /> },
  supplier: { cell: (r) => <SupplierCell vm={r.vm} /> },
}

/** 手机上的详细运维：同一张卡片往下展开其余字段，不让表格横向滚。 */
export function SlotExtra({ vm, now }: { vm: Vm; now: number }) {
  const r = rowData(vm, now)
  const readOnly = useVmActions().readOnly === true
  const scope = vm.gemini ? 'gemini' : isCodexVm(vm) ? 'gpt' : 'claude'
  const item = (id: string, node: ReactNode = COLS[id].cell(r, now)) => (
    <div key={id}>
      <dt>{colLabel(id, scope)}</dt>
      <dd>{node}</dd>
    </div>
  )
  return (
    <dl className='extra ve-extra'>
      {readOnly ? null : item('exit')}
      {item('sched', <PriorityText vm={vm} />)}
      {['fable', 'spend', 'tokens', 'perReq', 'cache'].map((id) => item(id))}
      <div>
        <dt>请求中 / 排队</dt>
        <dd>
          {r.inflight ?? '—'} / {r.queue ?? '—'}
        </dd>
      </div>
      {readOnly ? null : item('expiry')}
      {readOnly ? null : item('supplier')}
    </dl>
  )
}

// ---------- 表格 ----------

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

/** 把手所在表头格现在的宽度，拖动和键盘调宽都从它算起。 */
function headerWidth(handle: Element): number {
  return (
    handle.closest('[role="columnheader"]')?.getBoundingClientRect().width || 0
  )
}

type RowProps = {
  r: RowData
  now: number
  order: readonly string[]
  showSlotCode: boolean
  open: boolean
  selected: boolean
  onOpen: OpenSlot
  /** 传了就是批量勾选状态，点整行也是勾选。 */
  onToggle?: VmBatchSelection['onToggle']
  /** 在整页里第几行，从 1 起；表头是第 1 行。 */
  index: number
}

const VmTableRow = memo(function VmTableRow({
  r,
  now,
  order,
  showSlotCode,
  open,
  selected,
  onOpen,
  onToggle,
  index,
}: RowProps) {
  const { vm } = r
  const actions = useVmActions()
  const perms = useVmPerms(actions.perms)
  const readOnly = actions.readOnly === true
  const recoverable = allowedAction(vm, perms, readOnly).kind === 'recover'
  return (
    <div
      role='row'
      aria-rowindex={index}
      aria-selected={onToggle ? selected : undefined}
      data-vm-row={vm.id}
      data-open={open ? '' : undefined}
      data-selected={selected ? '' : undefined}
      onClick={(e) => {
        const target = e.target as Element
        // 菜单和弹窗挂在 body 上，但 React 事件仍会冒泡到这一行。
        if (!e.currentTarget.contains(target)) return
        if (target.closest(ROW_INTERACTIVE)) return
        if (String(globalThis.getSelection?.() ?? '')) return
        if (onToggle) onToggle(vm.id, e.shiftKey)
        else onOpen(vm)
      }}
    >
      {onToggle ? (
        <div role='cell' className='pick'>
          <Checkbox
            checked={selected}
            aria-label={`选择 ${slotDisplayTitle(vm)}`}
            onClick={(e) => onToggle(vm.id, e.shiftKey)}
          />
        </div>
      ) : null}
      <div role='cell' className='id'>
        <IdentityCell
          vm={vm}
          showSlotCode={showSlotCode}
          readOnly={readOnly}
          onOpen={onOpen}
        />
      </div>
      {order.map((id) => (
        <div
          key={id}
          role='cell'
          data-col-id={id}
          className={COLS[id].num ? 'num' : undefined}
        >
          {COLS[id].cell(r, now)}
        </div>
      ))}
      <div role='cell' className='ops'>
        {recoverable ? (
          <Button
            type='button'
            size='icon'
            variant='ghost'
            className='size-7 text-[color:var(--status-warn)]'
            aria-label={`解除受限 ${vm.id}`}
            title='解除受限'
            loading={actions.recoveringId === vm.id}
            onClick={(e) => actions.recover(vm, e.currentTarget)}
          >
            <RotateCcw />
          </Button>
        ) : null}
        <VmActionMenu vm={vm} />
      </div>
    </div>
  )
})

/** 详细运维的表格。排序和列布局由页面持有，工具栏上才能一起显示和清除。 */
export function VmTable({
  vms,
  allVms = vms,
  sortRevision = 0,
  savedOrder,
  scope = 'all',
  columns,
  sort,
  onSortChange,
  page = 1,
  onPageChange,
  onPageIds,
  showSlotCode = true,
  openId = null,
  selection,
  onOpen,
  initialScroll = 0,
}: {
  vms: Vm[]
  allVms?: Vm[]
  sortRevision?: number | null
  savedOrder?: RefObject<VmOrder | null>
  /** 当前平台，决定平台专属列的表头。 */
  scope?: string
  columns: TableColumns
  /** 排序列，靠前的优先；不认识的列忽略。 */
  sort: readonly VmTableSort[]
  onSortChange: (sort: VmTableSort[]) => void
  page?: number
  onPageChange: (page: number) => void
  /** 本页实际行序，供批量勾选和抽屉翻页使用。 */
  onPageIds?: (ids: string[]) => void
  showSlotCode?: boolean
  /** 抽屉里正开着的那台。 */
  openId?: string | null
  selection?: VmBatchSelection
  onOpen: OpenSlot
  /** 回到本页时先滚到这里；列表数据没到齐之前传 0。 */
  initialScroll?: number
}) {
  const now = useNow()
  const { order, hidden, firstWidth, widths, setOrder, setFirstWidth } = columns
  const readOnly = useVmActions().readOnly === true
  const shown = useMemo(
    () =>
      order.filter((id) => !hidden.includes(id) && colAllowed(id, readOnly)),
    [order, hidden, readOnly]
  )
  const [dragging, setDragging] = useState<string | null>(null)
  const [drop, setDrop] = useState<{
    id: string
    side: 'before' | 'after'
  } | null>(null)
  const [resizing, setResizing] = useState(false)
  const stopResize = useRef<(() => void) | null>(null)
  useEffect(() => () => stopResize.current?.(), [])

  const active = sort.filter(
    ({ key }) => colAllowed(key, readOnly) && isSortKey(key)
  )
  const byCode = active.length === 1 && active[0].key === 'code'
  const ordered = useVmOrder(
    allVms,
    active.length && sortRevision != null && !byCode
      ? JSON.stringify([active, sortRevision])
      : null,
    () => {
      if (!active.length) return allVms
      if (byCode)
        return sortVms(allVms, 'slot', active[0].dir === 1 ? 'asc' : 'desc')
      return sortRows(
        allVms.map((vm) => rowData(vm, now)),
        active
      ).map((r) => r.vm)
    },
    savedOrder
  )
  const rows = useMemo(() => {
    if (ordered === allVms) return vms.map((vm) => rowData(vm, now))
    const visible = new Set(vms.map((vm) => vm.id))
    return ordered
      .filter((vm) => visible.has(vm.id))
      .map((vm) => rowData(vm, now))
  }, [ordered, allVms, vms, now])
  const pages = Math.max(1, Math.ceil(rows.length / VM_TABLE_PAGE_SIZE))
  const current = Math.min(page, pages)
  const start = (current - 1) * VM_TABLE_PAGE_SIZE
  const pageRows = useMemo(
    () => rows.slice(start, start + VM_TABLE_PAGE_SIZE),
    [rows, start]
  )
  const pageIds = pageRows.map((r) => r.vm.id)
  const pageKey = pageIds.join('\n')
  useEffect(() => {
    onPageIds?.(pageKey ? pageKey.split('\n') : [])
  }, [onPageIds, pageKey])

  const scroller = useRef<HTMLDivElement>(null)
  useEffect(() => {
    if (initialScroll > 0 && scroller.current)
      scroller.current.scrollTop = initialScroll
  }, [initialScroll])
  const virtual = pageRows.length > LIST_VIRTUALIZE_THRESHOLD
  const virtualizer = useVirtualizer<HTMLDivElement, HTMLElement>({
    enabled: virtual,
    count: virtual ? pageRows.length : 0,
    getScrollElement: () => scroller.current,
    estimateSize: () => ROW_HEIGHT,
    getItemKey: (index) => pageRows[index]?.vm.id ?? index,
    overscan: 8,
    initialRect: DEFAULT_VIRTUAL_WINDOW_RECT,
    initialOffset: initialScroll,
  })
  const items = virtual ? virtualizer.getVirtualItems() : null
  const from = items ? (items[0]?.index ?? 0) : 0
  const to = items
    ? (items[items.length - 1]?.index ?? -1) + 1
    : pageRows.length

  const startResize = (
    e: ReactPointerEvent<HTMLDivElement>,
    apply: (width: number) => void
  ) => {
    e.preventDefault()
    e.stopPropagation()
    stopResize.current?.()
    const startX = e.clientX
    const width = headerWidth(e.currentTarget)
    setResizing(true)
    e.currentTarget.setPointerCapture?.(e.pointerId)
    const onMove = (ev: PointerEvent) => apply(width + ev.clientX - startX)
    const finish = () => {
      setResizing(false)
      window.removeEventListener('pointermove', onMove)
      window.removeEventListener('pointerup', finish)
      window.removeEventListener('pointercancel', finish)
      stopResize.current = null
    }
    window.addEventListener('pointermove', onMove)
    window.addEventListener('pointerup', finish)
    window.addEventListener('pointercancel', finish)
    stopResize.current = finish
  }

  /** ↑ / ↓ 在各行的打开按钮之间移动。 */
  const onKeyDown = (e: KeyboardEvent<HTMLElement>) => {
    if (e.key !== 'ArrowDown' && e.key !== 'ArrowUp') return
    const target = e.target as HTMLElement
    if (!target.hasAttribute('data-vm-open')) return
    const list = Array.from(
      e.currentTarget.querySelectorAll<HTMLElement>('[data-vm-open]')
    )
    const next = list[list.indexOf(target) + (e.key === 'ArrowDown' ? 1 : -1)]
    if (!next) return
    e.preventDefault()
    next.focus()
  }

  const picked = selection
    ? pageIds.filter((id) => selection.selectedIds.has(id)).length
    : 0
  const allPicked = pageIds.length > 0 && picked === pageIds.length

  /** 表头里可以排序的文字。 */
  const sortLabel = (key: string, label: string) => {
    if (!isSortKey(key)) return label
    const at = sort.findIndex((s) => s.key === key)
    const active = sort[at]
    const Icon = active?.dir === 1 ? ArrowUp : ArrowDown
    return (
      <button
        type='button'
        title='点击排序；按住 Shift 点击可叠加多列'
        onClick={(e) => {
          if (!dragging) onSortChange(nextColSort(sort, key, e.shiftKey))
        }}
      >
        {label}
        {active ? <Icon className='size-3' aria-hidden /> : null}
        {active && sort.length > 1 ? (
          <small>
            <span className='sr-only'>排序优先级</span>
            {at + 1}
          </small>
        ) : null}
      </button>
    )
  }
  // 读屏一次只认一列，报优先级最高的那列。
  const ariaSort = (key: string) =>
    sort[0]?.key === key
      ? sort[0].dir > 0
        ? 'ascending'
        : 'descending'
      : undefined

  return (
    <>
      <div
        ref={scroller}
        data-vm-table
        data-virtualized={virtual ? 'true' : undefined}
        className='ve-tw'
        // 屏幕很矮时至少露出五行，再不够就让页面滚动。
        style={{ '--ve-rows': Math.min(pageRows.length, 5) } as CSSProperties}
      >
        <div
          role='table'
          aria-label='槽位明细表'
          aria-rowcount={pageRows.length + 1}
          data-picking={selection ? '' : undefined}
          className='ve-dt'
          style={{
            gridTemplateColumns: buildVmTableGridTemplate(
              Boolean(selection),
              firstWidth,
              widths,
              shown
            ),
          }}
          onKeyDown={onKeyDown}
        >
          <div role='row' aria-rowindex={1} className='hd'>
            {selection ? (
              <div role='columnheader' className='pick'>
                <Checkbox
                  aria-label={pages > 1 ? '全选本页槽位' : '全选当前列表槽位'}
                  checked={allPicked ? true : picked ? 'indeterminate' : false}
                  disabled={!pageIds.length}
                  onCheckedChange={() =>
                    selection.onToggleMany?.(pageIds, !allPicked)
                  }
                />
              </div>
            ) : null}
            <div
              role='columnheader'
              aria-sort={ariaSort('name') ?? ariaSort('code')}
              className='id'
            >
              {showSlotCode ? (
                <span className='code'>{sortLabel('code', '编号')}</span>
              ) : null}
              {sortLabel('name', '账号')}
              <ColResizer
                id='first'
                width={firstWidth ?? undefined}
                resizing={resizing}
                min={FIRST_COL_MIN_WIDTH}
                max={FIRST_COL_MAX_WIDTH}
                valueNow={firstWidth ?? FIRST_COL_DEFAULT_MIN}
                label='拖拽调整首列宽度，双击或按 Home 键恢复完整显示'
                title='拖拽调整首列宽度；双击或按 Home 恢复完整显示'
                onPointerDown={(e) => startResize(e, setFirstWidth)}
                onReset={() => setFirstWidth(null)}
                onKeyDown={(e) => {
                  const { handled, next } = nextFirstColWidthForKey(
                    e.key,
                    firstWidth,
                    headerWidth(e.currentTarget)
                  )
                  if (!handled) return
                  e.preventDefault()
                  e.stopPropagation()
                  setFirstWidth(next)
                }}
              />
            </div>
            {shown.map((id, at) => (
              <div
                key={id}
                role='columnheader'
                data-col-id={id}
                aria-sort={ariaSort(id)}
                className={COLS[id].num ? 'num' : undefined}
                draggable
                tabIndex={0}
                aria-keyshortcuts='Alt+ArrowLeft Alt+ArrowRight'
                title='拖动调整列顺序；Alt+←/→ 移动'
                onDragStart={(e) => {
                  if ((e.target as HTMLElement).closest('[data-col-resizer]')) {
                    e.preventDefault()
                    return
                  }
                  e.dataTransfer.setData('text/plain', id)
                  e.dataTransfer.effectAllowed = 'move'
                  setDragging(id)
                }}
                onDragOver={(e) => {
                  if (!dragging || dragging === id) return
                  e.preventDefault()
                  e.dataTransfer.dropEffect = 'move'
                  const rect = e.currentTarget.getBoundingClientRect()
                  setDrop({
                    id,
                    side:
                      e.clientX < rect.left + rect.width / 2
                        ? 'before'
                        : 'after',
                  })
                }}
                onDrop={(e) => {
                  e.preventDefault()
                  const source = e.dataTransfer.getData('text/plain')
                  if (dragging === source && drop?.id === id) {
                    setOrder(moveCol(order, source, id, drop.side))
                  }
                  setDragging(null)
                  setDrop(null)
                }}
                onDragEnd={() => {
                  setDragging(null)
                  setDrop(null)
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
                  const neighbor = shown[at + (right ? 1 : -1)]
                  if (neighbor)
                    setOrder(
                      moveCol(order, id, neighbor, right ? 'after' : 'before')
                    )
                }}
              >
                {sortLabel(id, colLabel(id, scope))}
                <ColResizer
                  id={id}
                  width={widths[id]}
                  resizing={resizing}
                  onPointerDown={(e) =>
                    startResize(e, (width) => columns.setWidth(id, width))
                  }
                  onReset={() => columns.setWidth(id, null)}
                  onKeyDown={(e) => {
                    const { handled, next } = nextDataColWidthForKey(
                      e.key,
                      widths[id] ?? null,
                      headerWidth(e.currentTarget)
                    )
                    if (!handled) return
                    e.preventDefault()
                    e.stopPropagation()
                    columns.setWidth(id, next)
                  }}
                />
                {drop?.id === id ? (
                  <span aria-hidden className='drop' data-side={drop.side} />
                ) : null}
              </div>
            ))}
            <div role='columnheader' className='ops'>
              <span className='sr-only'>操作</span>
            </div>
          </div>
          {from > 0 ? (
            <div
              aria-hidden
              data-virtual-spacer='top'
              style={{ height: from * ROW_HEIGHT }}
            />
          ) : null}
          {pageRows.slice(from, to).map((r, i) => (
            <VmTableRow
              key={r.vm.id}
              r={r}
              now={now}
              order={shown}
              showSlotCode={showSlotCode}
              open={openId === r.vm.id}
              selected={selection?.selectedIds.has(r.vm.id) ?? false}
              onOpen={onOpen}
              onToggle={selection?.onToggle}
              index={from + i + 2}
            />
          ))}
          {to < pageRows.length ? (
            <div
              aria-hidden
              data-virtual-spacer='bottom'
              style={{ height: (pageRows.length - to) * ROW_HEIGHT }}
            />
          ) : null}
        </div>
      </div>
      <nav aria-label='槽位分页' className='ve-pager'>
        <span aria-live='polite'>
          {rows.length ? start + 1 : 0}–{start + pageRows.length}，共{' '}
          {rows.length} 台
        </span>
        {pages > 1
          ? Array.from({ length: pages }, (_, i) => i + 1).map((n) => (
              <button
                key={n}
                type='button'
                aria-label={`第 ${n} 页`}
                aria-current={n === current ? 'page' : undefined}
                onClick={() => {
                  onPageChange(n)
                  if (scroller.current) scroller.current.scrollTop = 0
                }}
              >
                {n}
              </button>
            ))
          : null}
      </nav>
    </>
  )
}
