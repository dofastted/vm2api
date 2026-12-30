import type {
  CredentialLifecycleSummary,
  Vm,
  VmClosedWindow,
  VmDetailPayload,
  VmKernelSnapshot,
  VmProxySnap,
} from '@/types/panel-vm'
import type { StatusTone } from '@/types/status'
import {
  Calendar,
  Clock,
  Flame,
  Globe,
  KeyRound,
  ShieldAlert,
} from 'lucide-react'
import { credTypeLabel, credTypeOf } from '@/lib/cred-type'
import {
  fableCardInfo,
  type ConcurrencyInfo,
  type RpmInfo,
  type VmCostSummary,
  type WeeklySplitSummary,
} from '@/lib/fable-status'
import { fmtExpiresAt, fmtNum, fmtUsd } from '@/lib/format'
import {
  formatRemainingShort,
  formatScopeLabel,
  reasonCodeLabel,
} from '@/lib/health-verdict'
import { resolveSubscriptionExpiry } from '@/lib/subscription-expiry'
import { tierVisual } from '@/lib/tier-visual'
import { cn } from '@/lib/utils'
import { isCodexVm, slotCodeOf, slotCustomName } from '@/lib/vm-kind'
import {
  accountStatus,
  accountUsable,
  credExpiry,
  poolStatus,
  proxyNamedLabel,
  restrictionBadgeText,
  restrictionCopy,
  restrictionUntilOf,
  scheduleStateLabel,
  slotNodeLabel,
  vmRunning,
  vmSessionOccupancy,
  warmupPhaseLabel,
} from '@/lib/vm-status'
import {
  closedWindowHint,
  formatWindowSpend,
  vmWeekOutcome,
} from '@/lib/vm-usage'
import {
  kernelHopReady,
  kernelProcessUp,
  wrapHealthLabel,
} from '@/lib/wrap-health'
import { StatusMark } from '@/components/status-mark'
import { supplierOfSlot } from '@/features/afo/types'
import { usePanelCapabilities } from '@/features/auth/capabilities'
import { ActiveUsageAction } from '@/features/vm/active-usage-action'
import { ClaudeResetActions } from '@/features/vm/claude-reset-actions'
import { CodexKernelHealthFields } from '@/features/vm/codex-kernel-health-card'
import { kernelRouteLabel } from '@/features/vm/dataplane-contract'
import { CircuitField } from '@/features/vm/detail-circuit-field'
import {
  Field,
  Meter,
  quotaWindowHint,
  ResetAt,
  VmLifetimeMetric,
} from '@/features/vm/detail-section-primitives'
import type { VmTodayCounts } from '@/features/vm/detail-today'
import { HealthScopePills } from '@/features/vm/health-status-badges'
import { KernelFeatTags } from '@/features/vm/kernel-feat-tags'
import { OpenaiPlanBadge } from '@/features/vm/openai-plan-badge'
import { OpenaiQuotaPanel } from '@/features/vm/openai-quota-panel'
import { proxyHealthOf } from '@/features/vm/proxy-health'
import { RuntimeChip } from '@/features/vm/runtime-chip'
import { ClaudeQuotaObservations } from '@/features/vm/usage-windows'
import { slotReason } from '@/features/vm/vm-brief-model'
import { VmMemoryBlock } from '@/features/vm/vm-memory-block'
import { useVmPerms } from '@/features/vm/vm-perms'
import {
  codexWindowMode,
  vmListState,
  vmWindows,
} from '@/features/vm/vm-rack-model'
import { VmSchedulingBlock } from '@/features/vm/vm-scheduling'
import { telemetryEnabled } from './telemetry-policy'
import { telemetryStatusLabel } from './telemetry-status'

type Props = {
  vm: Vm
  lifecycle?: CredentialLifecycleSummary | null
  kernel?: VmKernelSnapshot | null
  acc: Record<string, unknown>
  proxy: VmProxySnap
  now: number
  cost: VmCostSummary
  split: WeeklySplitSummary | null
  conc: ConcurrencyInfo
  rpm: RpmInfo | null
  today: VmTodayCounts
  billing?: VmDetailPayload['billing']
}

/** 上一个 5H 窗口结束时的已用比例与花费；窗口翻转前没有记录。 */
function PrevWindowMeter({ w }: { w: VmClosedWindow | null | undefined }) {
  if (!w) {
    return (
      <div className='flex items-baseline justify-between gap-2'>
        <span className='text-xs text-muted-foreground'>上个 5H 已用</span>
        <span className='text-[11px] text-muted-foreground'>
          暂无记录 · 窗口翻转后开始记录
        </span>
      </div>
    )
  }
  return (
    <Meter
      label='上个 5H 已用'
      value={w.used_ratio * 100}
      hint={closedWindowHint(w)}
    />
  )
}

type Verdict = {
  tone: StatusTone
  notes: string[]
}

/**
 * 可服务跟账号 `availability` / 凭证死活走。
 * wrap `rust_health.reachable` 是 hop 就绪（process_up 且 ready_slots>=1），
 * 不能当成槽不可用。
 */
function slotVerdict(
  vm: Vm,
  kernel: VmKernelSnapshot | null | undefined,
  proxy: VmProxySnap,
  now: number
): Verdict {
  const acc = accountStatus(vm)
  const proxyH = proxyHealthOf(vm, proxy)
  const hop = kernel?.rust_health
  const notes: string[] = []
  const proxyFailClosed =
    !!vm.has_token && proxyH.score === 0 && proxyH.tone.cls === 'bad'

  if (acc.cls === 'none') {
    return {
      tone: {
        key: 'none',
        text: '无凭证',
        cls: 'none',
        label: acc.text,
      },
      notes: [acc.text],
    }
  }
  if (acc.cls === 'bad' || proxyFailClosed) {
    const why = acc.cls === 'bad' ? acc.text : proxyH.tone.text
    return {
      tone: {
        key: 'bad',
        text: '不可服务',
        cls: 'bad',
        label: why,
      },
      notes: [why],
    }
  }
  if (acc.cls === 'off') {
    return {
      tone: {
        key: 'off',
        text: '未调度',
        cls: 'off',
        label: acc.text,
      },
      notes: [acc.text],
    }
  }
  if (acc.cls === 'warn' || acc.cls === 'caution') notes.push(acc.text)
  // 降智账号调度侧可能没有受限标记，原因和色调跟列表保持一致。
  const degraded = !notes.length && vmListState(vm) === 'restricted'
  if (degraded) notes.push(slotReason(vm, now))
  if (hop && kernelProcessUp(hop) && !kernelHopReady(hop)) {
    notes.push('CLI 未就绪')
  }
  return {
    tone: {
      key: 'ok',
      text: accountUsable(vm) ? '可服务' : acc.text,
      cls: degraded ? 'warn' : acc.cls,
      label: notes.join(' · ') || '凭证有效',
    },
    notes,
  }
}

function workerLabel(value: unknown) {
  const raw = String(value || '').trim()
  if (raw === 'rust') return 'Rust'
  return raw || '—'
}

function topologyLabel(
  topology: VmKernelSnapshot['process_topology'] | undefined
) {
  if (topology?.rust_pid1) return 'kernel PID1'
  return '未知'
}

function money(value: unknown): number {
  const n = Number(value)
  return Number.isFinite(n) ? n : 0
}

function compactShortDate(iso: string | null | undefined, now: number): string {
  if (!iso) return '—'
  const ts = Date.parse(iso)
  if (!Number.isFinite(ts)) return iso
  const d = new Date(ts)
  const pad = (n: number) => String(n).padStart(2, '0')
  const base = `${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}`
  if (now > ts) {
    const days = Math.floor((now - ts) / 86_400_000)
    if (days >= 1) return `${base} · ${days}天`
  }
  return base
}

/** 参考图风格分段胶囊：左侧灰底标签 + 右侧等宽数值。 */
function MetaCapsule({
  label,
  value,
  tone = 'neutral',
  title,
}: {
  label: string
  value: string
  tone?: 'neutral' | 'ok' | 'caution' | 'warn' | 'bad'
  title?: string
}) {
  const valueTone =
    tone === 'bad'
      ? 'text-[color:var(--status-bad)]'
      : tone === 'warn'
        ? 'text-[color:var(--status-warn)]'
        : tone === 'caution'
          ? 'text-[color:var(--status-caution)]'
          : tone === 'ok'
            ? 'text-[color:var(--status-ok)]'
            : 'text-foreground'
  return (
    <span
      title={title}
      className='inline-flex min-w-0 items-center overflow-hidden rounded-md border border-border/75 bg-muted/30 text-[11px] leading-none tabular-nums'
    >
      <span className='border-r border-border/70 bg-muted/60 px-2 py-1 text-muted-foreground'>
        {label}
      </span>
      <span
        className={cn('truncate px-2 py-1 font-mono font-medium', valueTone)}
      >
        {value}
      </span>
    </span>
  )
}

/** 参考图风格 2 列紧凑进度条行（仅真实指标）。 */
function GaugeRow({
  label,
  used,
  max,
  suffix,
  danger = false,
  title,
}: {
  label: string
  used: number
  max: number
  suffix?: string
  danger?: boolean
  title?: string
}) {
  const pct = max > 0 ? Math.max(0, Math.min(100, (used / max) * 100)) : 0
  const fill =
    danger || pct >= 100
      ? 'bg-[color:var(--status-bad)]'
      : pct >= 85
        ? 'bg-[color:var(--status-caution)]'
        : 'bg-[color:var(--status-ok)]'
  return (
    <div
      title={title}
      className='grid grid-cols-[minmax(4.5rem,auto)_1fr_auto] items-center gap-2.5 text-xs'
    >
      <span className='truncate text-muted-foreground'>{label}</span>
      <div className='h-1.5 overflow-hidden rounded-full bg-muted'>
        <div
          className={cn('h-full rounded-full transition-all', fill)}
          style={{ width: `${pct}%` }}
        />
      </div>
      <span className='font-mono text-xs font-semibold tabular-nums'>
        <span
          className={cn(
            (danger || pct >= 100) && 'text-[color:var(--status-caution)]'
          )}
        >
          {fmtNum(used)}
        </span>
        <span className='font-normal text-muted-foreground'>
          /{max > 0 ? fmtNum(max) : '不限'}
          {suffix ? ` ${suffix}` : ''}
        </span>
      </span>
    </div>
  )
}

export function VmStatusBoard(props: Props) {
  const perms = useVmPerms()
  const { revealNode } = usePanelCapabilities()
  const {
    vm,
    lifecycle,
    kernel,
    acc,
    proxy,
    now,
    cost,
    split,
    conc,
    rpm,
    today,
    billing,
  } = props
  const verdict = slotVerdict(vm, kernel, proxy, now)
  const proxyH = proxyHealthOf(vm, proxy)
  const fable = fableCardInfo(vm)
  const windows = vmWindows(vm, now)
  const weeklyOnly = codexWindowMode(vm) === 'weekly_only'
  const five = windows.find((w) => w.key === '5h')
  const seven = windows.find((w) => w.key === '7d')
  const u5 = five?.pct ?? null
  const u7 = seven?.pct ?? null
  const cost5 = money(vm.window_5h_cost ?? acc.window_5h_cost ?? cost.w)
  const cost7 = money(vm.window_7d_cost ?? acc.window_7d_cost)
  const tok7 = money(vm.window_7d_tokens ?? acc.window_7d_tokens)
  const fableCost = money(acc.window_fable_cost ?? vm.window_fable_cost)
  const live5 = formatWindowSpend(cost5, vm.estimate_5h)
  const proj5 = billing?.window_5h_projection
  const proj7 = billing?.window_7d_projection
  // 本窗口用量太低算不出时，总额度借上个窗口的「花费 ÷ 结束时已用」。
  const spend5 =
    proj5?.source === 'previous' &&
    proj5.total_usd != null &&
    proj5.remaining_usd != null
      ? {
          costText: `${fmtUsd(cost5, 2)} / ≈${fmtUsd(proj5.total_usd, 2)}`,
          remainText: `余 ${fmtUsd(proj5.remaining_usd, 2)}（按上个窗口）`,
        }
      : live5
  const live7 = formatWindowSpend(cost7, vm.estimate_7d)
  const spend7 =
    proj7?.source === 'previous' &&
    proj7.total_usd != null &&
    proj7.remaining_usd != null
      ? {
          costText: `${fmtUsd(cost7, 2)} / ≈${fmtUsd(proj7.total_usd, 2)}`,
          remainText: `余 ${fmtUsd(proj7.remaining_usd, 2)}（按上个窗口）`,
        }
      : live7
  const spendFable = formatWindowSpend(fableCost, vm.estimate_fable)
  const telemetry = kernel?.telemetry
  const topology = kernel?.process_topology
  const route = kernelRouteLabel(
    vm.resolved_dataplane,
    vm.resolved_crag_kernel_version
  )
  const rust = wrapHealthLabel(
    kernel?.rust_health,
    vm.resolved_dataplane === 'crag' ? route : 'cli-hop'
  )

  const rawEmail =
    String(vm.email || '').trim() ||
    (typeof acc.email === 'string' ? acc.email : '') ||
    ''
  const slotCode = slotCodeOf(vm)
  const customName = slotCustomName(vm)
  const tier = tierVisual(vm)
  const subExpiry = resolveSubscriptionExpiry(vm, now)
  const tokenExp = credExpiry(vm)
  const tokenExpAt = vm.worker_credential?.expires_at || vm.expires_at
  const credKind = credTypeOf(vm)
  const week = vmWeekOutcome(vm)
  const weekRate =
    week.known && week.success + week.fail > 0
      ? (week.success / (week.success + week.fail)) * 100
      : null
  const occ = vmSessionOccupancy(vm)
  const activeHours = vm.active_hours
  const shiftZone =
    vm.active_hours_timezone || activeHours?.timezone || vm.timezone || 'UTC'
  const shiftLabel = activeHours
    ? vm.active_hours_active === false
      ? `休息中 ${activeHours.start}→${activeHours.end}`
      : `上班中 ${activeHours.start}→${activeHours.end}`
    : '全天'
  const proxyGeoWhere = [proxy.geo?.country, proxy.geo?.city]
    .filter(Boolean)
    .join(' ')
  const supplier = supplierOfSlot(vm)
  const supplierLabel =
    supplier?.supplier_name?.trim() || supplier?.supplier_id?.trim() || null
  const noteText = typeof vm.note === 'string' ? vm.note.trim() : ''
  const ownerId =
    perms.admin && typeof vm.owner_user_id === 'string'
      ? vm.owner_user_id.trim()
      : ''
  const refreshError =
    typeof vm.refresh_error === 'string' ? vm.refresh_error.trim() : ''
  const activeCooldowns = (vm.model_cooldowns || []).filter(
    (cd) => cd && cd.cooldown_until_ms > now
  )
  const rankReasonLabel = vm.schedule_rank_reason
    ? vm.schedule_rank_reason === 'eligible'
      ? '可调度'
      : reasonCodeLabel(vm.schedule_rank_reason)
    : null
  const rankSummary =
    vm.schedule_rank != null
      ? rankReasonLabel && vm.schedule_rank_reason !== 'eligible'
        ? `#${vm.schedule_rank} · ${rankReasonLabel}`
        : `#${vm.schedule_rank}`
      : rankReasonLabel

  return (
    <section className='overflow-hidden rounded-xl border border-border/85 bg-card'>
      {/* 顶部账号总览头（参考图风格：代号+实心档位徽标 / 粗体邮箱 / 语义状态胶囊 / 班次与元信息条 / 出口与运行时条） */}
      <div className='border-b border-border/75 bg-gradient-to-b from-muted/35 to-transparent p-3.5 sm:p-4'>
        <div className='flex flex-wrap items-start justify-between gap-2'>
          <div className='min-w-0'>
            <div className='flex flex-wrap items-center gap-x-2 gap-y-0.5 text-xs text-muted-foreground'>
              <span className='font-mono font-medium text-foreground/80 tabular-nums'>
                {slotCode || vm.id}
              </span>
              {customName ? (
                <span className='truncate' title={customName}>
                  {customName}
                </span>
              ) : null}
              <span className='text-muted-foreground/60'>·</span>
              <span>
                {isCodexVm(vm) ? 'OpenAI / Codex' : 'Anthropic / Claude'}
              </span>
            </div>
            <div className='mt-1 flex flex-wrap items-baseline gap-x-2.5 gap-y-1'>
              <h2 className='sr-only'>现状</h2>
              <span
                className='text-base font-bold tracking-tight break-all text-foreground sm:text-lg'
                title={rawEmail || undefined}
              >
                {rawEmail || '未绑定邮箱'}
              </span>
              <span className='text-xs text-muted-foreground'>
                {verdict.notes.length
                  ? verdict.notes.join(' · ')
                  : '这槽现在可以接推理'}
              </span>
            </div>
          </div>

          <div className='flex shrink-0 items-center gap-1.5'>
            {isCodexVm(vm) ? (
              <OpenaiPlanBadge vm={vm} size='sm' />
            ) : tier.key !== 'none' ? (
              <span
                className={cn(
                  'inline-flex items-center rounded-md px-2.5 py-1 text-xs font-bold tracking-wide uppercase shadow-xs',
                  tier.badge
                )}
              >
                {tier.label}
              </span>
            ) : null}
            <StatusMark tone={verdict.tone} variant='pill' />
          </div>
        </div>

        {/* 语义状态与属性胶囊行 */}
        <div className='mt-2.5 flex flex-wrap items-center gap-1.5'>
          <span
            className={cn(
              'inline-flex items-center gap-1.5 rounded-full border px-2 py-0.5 text-[11px] font-medium',
              vm.active_hours_active === false
                ? 'border-[color:var(--status-caution-border)] bg-[color:var(--status-caution-bg)] text-[color:var(--status-caution)]'
                : 'border-[color:var(--status-ok-border)] bg-[color:var(--status-ok-bg)] text-[color:var(--status-ok)]'
            )}
          >
            <span
              aria-hidden
              className={cn(
                'size-1.5 rounded-full',
                vm.active_hours_active === false
                  ? 'bg-[color:var(--status-caution)]'
                  : 'bg-[color:var(--status-ok)]'
              )}
            />
            {shiftLabel}
          </span>
          {credKind !== 'none' ? (
            <span className='inline-flex items-center gap-1 rounded-full border border-border/80 bg-muted/45 px-2 py-0.5 text-[11px] font-medium text-foreground/85'>
              <KeyRound className='size-3 text-muted-foreground' aria-hidden />
              {credTypeLabel(credKind)}
              {vm.has_refresh ? ' · 可刷新' : ''}
            </span>
          ) : null}
          <StatusMark tone={accountStatus(vm)} variant='pill' />
          <StatusMark tone={poolStatus(vm)} variant='pill' />
          <StatusMark tone={proxyH.tone} variant='pill' />
          <StatusMark
            tone={{
              key: vmRunning(vm) ? 'ok' : 'off',
              text: vmRunning(vm) ? '运行' : '停止',
              cls: vmRunning(vm) ? 'ok' : 'off',
            }}
            variant='pill'
          />
          {subExpiry ? (
            <span
              title={subExpiry.title}
              className={cn(
                'inline-flex items-center gap-1 rounded-full border px-2 py-0.5 text-[11px] font-medium tabular-nums',
                subExpiry.tone === 'bad'
                  ? 'border-[color:var(--status-bad-border)] bg-[color:var(--status-bad-bg)] text-[color:var(--status-bad)]'
                  : subExpiry.tone === 'warn' || subExpiry.tone === 'caution'
                    ? 'border-[color:var(--status-caution-border)] bg-[color:var(--status-caution-bg)] text-[color:var(--status-caution)]'
                    : 'border-border/75 bg-muted/40 text-muted-foreground'
              )}
            >
              <Calendar className='size-3' aria-hidden />
              订阅 {subExpiry.badgeText}
            </span>
          ) : null}
          {vm.daily_sessions?.blocked ? (
            <span className='inline-flex items-center gap-1 rounded-full border border-[color:var(--status-bad-border)] bg-[color:var(--status-bad-bg)] px-2 py-0.5 text-[11px] font-medium text-[color:var(--status-bad)] tabular-nums'>
              <ShieldAlert className='size-3' aria-hidden />
              新会话满 {vm.daily_sessions.used}/{vm.daily_sessions.limit}
            </span>
          ) : null}
          {vm.warmup ? (
            <span
              title={`预热累计 ${vm.warmup.accumulated_minutes} 分钟 · 目标 ${vm.warmup.target_rpm} RPM`}
              className={cn(
                'inline-flex items-center gap-1 rounded-full border px-2 py-0.5 text-[11px] font-medium tabular-nums',
                vm.warmup.phase === 'abnormal'
                  ? 'border-[color:var(--status-bad-border)] bg-[color:var(--status-bad-bg)] text-[color:var(--status-bad)]'
                  : vm.warmup.phase === 'paused'
                    ? 'border-[color:var(--status-caution-border)] bg-[color:var(--status-caution-bg)] text-[color:var(--status-caution)]'
                    : 'border-[color:var(--status-ok-border)] bg-[color:var(--status-ok-bg)] text-[color:var(--status-ok)]'
              )}
            >
              <Flame className='size-3' aria-hidden />
              {warmupPhaseLabel[vm.warmup.phase]} ·{' '}
              {vm.warmup.accumulated_minutes}m
            </span>
          ) : null}
          {refreshError ? (
            <span
              title={`凭证刷新错误：${refreshError}`}
              className='inline-flex max-w-64 items-center gap-1 truncate rounded-full border border-[color:var(--status-bad-border)] bg-[color:var(--status-bad-bg)] px-2 py-0.5 text-[11px] font-medium text-[color:var(--status-bad)]'
            >
              <ShieldAlert className='size-3 shrink-0' aria-hidden />
              <span className='truncate'>刷新错误 · {refreshError}</span>
            </span>
          ) : null}
          <HealthScopePills
            vm={vm}
            now={now}
            canRecover={Boolean(perms.power || perms.admin)}
            canUnban={Boolean(perms.admin)}
          />
        </div>

        {/* 工作时段 + 分段元信息胶囊 */}
        <div className='mt-2.5 flex flex-wrap items-center gap-x-3 gap-y-1.5 text-[11.5px] text-muted-foreground'>
          <span className='inline-flex items-center gap-1.5 tabular-nums'>
            <Clock className='size-3.5 text-muted-foreground/80' aria-hidden />
            {activeHours ? (
              <>
                上班{' '}
                <strong className='font-mono font-medium text-foreground'>
                  {activeHours.start}
                </strong>{' '}
                → 下班{' '}
                <strong className='font-mono font-medium text-foreground'>
                  {activeHours.end}
                </strong>
              </>
            ) : (
              <>
                上班{' '}
                <strong className='font-mono font-medium text-foreground'>
                  00:00
                </strong>{' '}
                → 下班{' '}
                <strong className='font-mono font-medium text-foreground'>
                  23:59
                </strong>
              </>
            )}
            <span className='text-muted-foreground/75'>· {shiftZone}</span>
          </span>
        </div>

        <div className='mt-2 flex flex-wrap items-center gap-1.5'>
          {lifecycle?.loaded_at ? (
            <MetaCapsule
              label='上号'
              value={compactShortDate(lifecycle.loaded_at, now)}
              title={`凭证加载于 ${fmtExpiresAt(lifecycle.loaded_at)}`}
            />
          ) : null}
          {subExpiry ? (
            <MetaCapsule
              label='订阅'
              value={`~${subExpiry.badgeText}`}
              tone={subExpiry.tone === 'muted' ? 'neutral' : subExpiry.tone}
              title={subExpiry.title}
            />
          ) : null}
          {vm.has_token || vm.siwc ? (
            <MetaCapsule
              label='凭证'
              value={
                tokenExp.text +
                (tokenExpAt ? ` · ${fmtExpiresAt(tokenExpAt)}` : '')
              }
              tone={
                tokenExp.cls === 'bad'
                  ? 'bad'
                  : tokenExp.cls === 'warn' || tokenExp.cls === 'caution'
                    ? 'caution'
                    : 'ok'
              }
            />
          ) : null}
          {week.known ? (
            <MetaCapsule
              label='7D 健康'
              value={
                weekRate != null
                  ? `${weekRate.toFixed(1)}% · ${fmtNum(week.success)}/${fmtNum(week.fail)}`
                  : `${fmtNum(week.success)} 成功 / ${fmtNum(week.fail)} 失败`
              }
              tone={
                week.fail === 0
                  ? 'ok'
                  : weekRate != null && weekRate < 85
                    ? 'bad'
                    : 'caution'
              }
              title='近 7 天额度窗口内请求成功 / 失败统计'
            />
          ) : null}
          {supplierLabel ? (
            <MetaCapsule
              label='来源'
              value={supplierLabel}
              title={
                supplier?.supplier_email
                  ? `${supplierLabel} (${supplier.supplier_email})`
                  : supplierLabel
              }
            />
          ) : null}
          {rankSummary ? (
            <MetaCapsule
              label='排序'
              value={rankSummary}
              tone={vm.schedule_rank != null ? 'ok' : 'caution'}
              title={
                vm.schedule_rank_reason
                  ? `调度器实时排序原因：${vm.schedule_rank_reason}`
                  : undefined
              }
            />
          ) : null}
        </div>
        {noteText ? (
          <p
            className='mt-2 truncate text-[11.5px] text-muted-foreground'
            title={noteText}
          >
            备注：{noteText}
          </p>
        ) : null}

        {/* 点分隔运行时 & 出口代理条 */}
        <div className='mt-2.5 flex flex-wrap items-center gap-x-2 gap-y-1 text-xs text-muted-foreground'>
          <RuntimeChip vm={vm} />
          {revealNode ? (
            <>
              <span className='text-muted-foreground/50'>·</span>
              <span className='font-mono text-[11.5px]'>
                {slotNodeLabel(vm, true)}
              </span>
            </>
          ) : null}
          <span className='text-muted-foreground/50'>·</span>
          <span className='inline-flex max-w-full items-center gap-1.5 rounded-full border border-border/75 bg-muted/40 px-2 py-0.5 font-mono text-[11px] text-foreground/85'>
            <Globe
              className='size-3 shrink-0 text-muted-foreground'
              aria-hidden
            />
            <span className='truncate'>{proxyNamedLabel(proxy)}</span>
            {proxyGeoWhere ? (
              <span className='text-muted-foreground'>· {proxyGeoWhere}</span>
            ) : null}
            {proxy.latency_ms != null ? (
              <span className='text-muted-foreground tabular-nums'>
                {Math.round(proxy.latency_ms)}ms
              </span>
            ) : null}
          </span>
          {!isCodexVm(vm) ? (
            <>
              <span className='text-muted-foreground/50'>·</span>
              <span className='font-mono text-[11px] text-muted-foreground'>
                {route}
              </span>
            </>
          ) : null}
        </div>
      </div>

      {/* 主体三栏：左额度进度条 / 中消费账本与实时容量 / 右调度与运行明细 */}
      <div className='grid xl:grid-cols-[minmax(0,1.2fr)_minmax(0,1fr)_minmax(0,0.95fr)]'>
        {/* 栏 1：额度窗口与操作 */}
        <div className='min-w-0 p-3.5 sm:p-4 xl:pr-5'>
          <div className='flex items-center justify-between gap-2'>
            <h3 className='text-sm font-semibold'>额度</h3>
            {!isCodexVm(vm) && !vm.siwc ? (
              <span className='text-[11px] text-muted-foreground'>
                进度条竖线为闸门阈值
              </span>
            ) : null}
          </div>
          <div className='mt-3 grid gap-3'>
            {vm.siwc ? (
              <p className='text-sm text-muted-foreground'>
                SIWC 账号不参与调度，不读取额度。
              </p>
            ) : isCodexVm(vm) ? (
              <>
                <OpenaiQuotaPanel
                  vm={vm}
                  now={now}
                  cost5={cost5}
                  cost7={cost7}
                  proj5={proj5}
                  proj7={proj7}
                />
                {!weeklyOnly && (five || billing?.prev_window_5h) ? (
                  <PrevWindowMeter w={billing?.prev_window_5h} />
                ) : null}
              </>
            ) : (
              <>
                <Meter
                  label='本窗口 5H 已用'
                  value={u5}
                  gate={
                    vm.quota_policy ? vm.quota_policy.limit_5h * 100 : undefined
                  }
                  hint={[
                    u5 == null
                      ? (five?.note ?? '未探测')
                      : quotaWindowHint(u5, five?.reset, now),
                    spend5.costText,
                    spend5.remainText,
                  ]
                    .filter(Boolean)
                    .join(' · ')}
                />
                <PrevWindowMeter w={billing?.prev_window_5h} />
                <Meter
                  label='7 天已用'
                  value={u7}
                  gate={
                    vm.quota_policy ? vm.quota_policy.limit_7d * 100 : undefined
                  }
                  hint={[
                    u7 == null
                      ? (seven?.note ?? '未探测')
                      : quotaWindowHint(u7, seven?.reset, now),
                    spend7.costText,
                    spend7.remainText,
                  ]
                    .filter(Boolean)
                    .join(' · ')}
                />
                {fable.usedPct != null ? (
                  <Meter
                    label='Fable 已用'
                    value={fable.usedPct}
                    hint={[
                      ...fable.bits,
                      spendFable.costText,
                      spendFable.remainText,
                    ]
                      .filter(Boolean)
                      .join(' · ')}
                  />
                ) : (
                  <div className='flex items-center justify-between gap-2 text-sm'>
                    <span className='text-xs text-muted-foreground'>Fable</span>
                    <span>{fable.badgeText}</span>
                  </div>
                )}
                {split ? (
                  <div className='grid min-w-0 grid-cols-1 gap-3 sm:grid-cols-2'>
                    <Meter
                      label='常规周额度'
                      value={Math.min(100, split.regularFill)}
                      hint={`周限 ${(split.regularUsed * 100).toFixed(1)}%`}
                    />
                    <Meter
                      label='Fable 周额度'
                      value={Math.min(100, split.fableFill)}
                      hint={`周限 ${(split.fableUsed * 100).toFixed(1)}%`}
                    />
                  </div>
                ) : null}
                <ClaudeQuotaObservations vm={vm} now={now} />
                <ActiveUsageAction vm={vm} />
                <ClaudeResetActions
                  vm={vm}
                  now={now}
                  usage={{
                    fiveHour: u5,
                    sevenDay: u7,
                    fable: fable.usedPct,
                    sevenDayGate: vm.quota_policy
                      ? vm.quota_policy.limit_7d * 100
                      : null,
                  }}
                />
              </>
            )}
          </div>
        </div>

        {/* 栏 2：消费账本（参考图右栏样式）+ 2 列实时容量进度条 + 调度块 */}
        <div className='min-w-0 border-t border-border/75 p-3.5 sm:p-4 xl:border-t-0 xl:border-l xl:px-5'>
          <h3 className='text-sm font-semibold'>消耗与容量</h3>

          {/* 消费账本：今日 / 周期窗口 / 全生命周期总消耗 */}
          <div className='mt-3 grid min-w-0 grid-cols-2 gap-3 rounded-lg border border-border/70 bg-muted/20 p-3'>
            <div className='min-w-0'>
              <div className='text-xs text-muted-foreground'>
                今日 · 北京时间
              </div>
              <div className='mt-0.5 font-mono text-lg font-bold tabular-nums'>
                {fmtUsd(
                  Number(acc.today_cost ?? vm.today_cost ?? cost.today),
                  2
                )}
              </div>
              <div className='text-[11px] text-muted-foreground tabular-nums'>
                {fmtNum(today.requests)} req
              </div>
            </div>
            <div className='min-w-0'>
              <div className='text-xs text-muted-foreground'>
                {weeklyOnly ? '7d' : '5h'} 窗口
              </div>
              <div className='mt-0.5 font-mono text-lg font-bold tabular-nums'>
                {fmtUsd(weeklyOnly ? cost7 : cost.w, 2)}
              </div>
              <div className='text-[11px] text-muted-foreground tabular-nums'>
                {fmtNum(weeklyOnly ? tok7 : cost.tok)} tok
              </div>
            </div>
            {!weeklyOnly ? (
              <div className='col-span-2 flex items-baseline justify-between gap-2 border-t border-border/60 pt-2 text-xs tabular-nums'>
                <span className='text-muted-foreground'>7D 窗口累计</span>
                <span className='font-mono font-semibold text-foreground'>
                  {fmtUsd(cost7, 2)}
                  <span className='ml-2 font-normal text-muted-foreground'>
                    {fmtNum(tok7)} tok
                  </span>
                </span>
              </div>
            ) : null}
            <VmLifetimeMetric
              vm={vm}
              lifecycle={lifecycle}
              className='col-span-2 border-t border-border/60 pt-2'
            />
          </div>

          {/* 参考图风格 2 列紧凑实时容量条（仅展示当前槽真实存在且有上限的指标） */}
          <div className='mt-3 grid grid-cols-1 gap-x-4 gap-y-2 rounded-lg border border-border/60 bg-background/50 p-2.5 sm:grid-cols-2'>
            {occ && occ.used != null ? (
              <GaugeRow
                label='席位'
                used={occ.used}
                max={occ.max ?? 0}
                title={`${occ.label} ${occ.used}/${occ.max ?? '不限'}`}
              />
            ) : null}
            <GaugeRow
              label='并发'
              used={conc.inf}
              max={conc.max}
              title={`同时请求数 ${conc.inf}/${conc.max || '不限'}`}
            />
            {rpm && rpm.max > 0 ? (
              <GaugeRow
                label='RPM'
                used={rpm.n}
                max={rpm.max}
                title={`每分钟请求数 ${rpm.n}/${rpm.max}`}
              />
            ) : null}
            {!isCodexVm(vm) &&
            vm.daily_sessions &&
            vm.daily_sessions.source !== 'unsupported' &&
            vm.daily_sessions.limit > 0 ? (
              <GaugeRow
                label='今日会话'
                used={vm.daily_sessions.used}
                max={vm.daily_sessions.limit}
                danger={vm.daily_sessions.blocked}
                title={`今日新会话 ${vm.daily_sessions.used}/${vm.daily_sessions.limit}`}
              />
            ) : null}
          </div>

          <div className='mt-3 space-y-2'>
            <VmSchedulingBlock vm={vm} conc={conc} rpm={rpm} />
            <VmMemoryBlock vm={vm} />
          </div>
        </div>

        {/* 栏 3：账号与运行明细 */}
        <div className='min-w-0 border-t border-border/75 p-3.5 sm:p-4 xl:border-t-0 xl:border-l xl:pl-5'>
          <h3 className='text-sm font-semibold'>运行与明细</h3>
          <div className='mt-2.5 divide-y'>
            <Field label='邮箱' compact>
              {/* 详情面管理员审阅用：完整邮箱直出，不做脱敏 */}
              <span className='text-xs break-all' title={rawEmail || undefined}>
                {rawEmail || '未绑定邮箱'}
              </span>
            </Field>
            {isCodexVm(vm) ? (
              <Field label='平台' compact>
                <div className='flex flex-wrap items-center gap-1.5'>
                  <span>OpenAI / Codex</span>
                  <RuntimeChip vm={vm} />
                </div>
              </Field>
            ) : (
              <>
                <Field label='镜像' compact>
                  <div className='space-y-1'>
                    <div className='flex flex-wrap items-center gap-1.5'>
                      <span>{String(vm.kernel || '—')}</span>
                      <RuntimeChip vm={vm} />
                    </div>
                    <KernelFeatTags kernel={vm.kernel} />
                  </div>
                </Field>
                <Field label='Worker' compact>
                  {workerLabel(
                    (vm.runtime as Record<string, unknown> | undefined)?.worker
                  )}
                </Field>
              </>
            )}
            <Field label='调度状态' compact>
              <span className='inline-flex flex-wrap items-center gap-1.5'>
                <span>{scheduleStateLabel(vm)}</span>
                {vmListState(vm) === 'restricted' ? (
                  <span className='rounded bg-[color:var(--status-caution-bg)] px-1.5 py-0.5 text-[11px] font-medium text-[color:var(--status-caution)]'>
                    受限 · {restrictionBadgeText(vm) ?? slotReason(vm, now)}
                  </span>
                ) : null}
              </span>
            </Field>
            <Field label='限制至' compact>
              {restrictionUntilOf(vm) ? (
                <ResetAt value={restrictionUntilOf(vm)} now={now} />
              ) : (
                '—'
              )}
            </Field>
            <Field label='冷却' compact>
              {restrictionCopy(vm)}
            </Field>
            {activeCooldowns.length > 0 ? (
              <Field label='模型冷却' compact>
                <div className='flex flex-wrap gap-1'>
                  {activeCooldowns.map((cd) => {
                    const rem = formatRemainingShort(cd.cooldown_until_ms, now)
                    const label = reasonCodeLabel(cd.reason)
                    return (
                      <span
                        key={`${cd.model_scope}:${cd.reason}`}
                        title={`${formatScopeLabel(cd.model_scope)} · ${label} · 解除于 ${new Date(cd.cooldown_until_ms).toLocaleString()}`}
                        className='inline-flex items-center gap-1 rounded border border-[color:var(--status-caution-border)] bg-[color:var(--status-caution-bg)] px-1.5 py-0.5 text-[11px] text-[color:var(--status-caution)] tabular-nums'
                      >
                        <span className='font-medium'>
                          {formatScopeLabel(cd.model_scope)}
                        </span>
                        <span className='opacity-80'>{label}</span>
                        {rem ? (
                          <span className='font-mono'>· {rem}</span>
                        ) : null}
                      </span>
                    )
                  })}
                </div>
              </Field>
            ) : null}
            {rankSummary ? (
              <Field label='调度排序' compact>
                <span className='font-mono text-xs tabular-nums'>
                  {vm.schedule_rank != null ? `#${vm.schedule_rank}` : '未入池'}
                  {rankReasonLabel ? ` · ${rankReasonLabel}` : ''}
                </span>
              </Field>
            ) : null}
            {vm.warmup ? (
              <Field label='预热' compact>
                <span className='text-xs tabular-nums'>
                  {warmupPhaseLabel[vm.warmup.phase]} · 累计{' '}
                  {vm.warmup.accumulated_minutes} 分钟 · 目标{' '}
                  {vm.warmup.target_rpm} RPM
                </span>
              </Field>
            ) : null}
            {refreshError ? (
              <Field label='刷新错误' compact>
                <span className='text-xs break-all text-[color:var(--status-bad)]'>
                  {refreshError}
                  {vm.refresh_error_at
                    ? ` (${fmtExpiresAt(vm.refresh_error_at)})`
                    : ''}
                </span>
              </Field>
            ) : null}
            {supplierLabel ? (
              <Field label='供应商' compact>
                <span className='text-xs'>
                  {supplierLabel}
                  {supplier?.supplier_tier
                    ? ` · ${supplier.supplier_tier}`
                    : ''}
                </span>
              </Field>
            ) : null}
            {ownerId ? (
              <Field label='归属用户' compact>
                <span className='font-mono text-xs break-all'>{ownerId}</span>
              </Field>
            ) : null}
            {noteText ? (
              <Field label='备注' compact>
                <span className='text-xs break-words'>{noteText}</span>
              </Field>
            ) : null}
            <CircuitField vm={vm} now={now} />
            <Field label='代理' compact>
              <span className='font-mono text-xs'>
                {proxyNamedLabel(proxy)}
              </span>
            </Field>
            {isCodexVm(vm) ? null : (
              <>
                {vm.daily_sessions &&
                vm.daily_sessions.source !== 'unsupported' ? (
                  <Field label='今日新会话' compact>
                    <div className='space-y-0.5 tabular-nums'>
                      <div
                        className={
                          vm.daily_sessions.blocked
                            ? 'font-medium text-[color:var(--status-caution)]'
                            : undefined
                        }
                      >
                        {vm.daily_sessions.used} /{' '}
                        {vm.daily_sessions.limit > 0
                          ? vm.daily_sessions.limit
                          : '不限'}
                        {vm.daily_sessions.pending > 0
                          ? `（在途 ${vm.daily_sessions.pending}）`
                          : ''}
                      </div>
                      <div className='text-[11px] text-muted-foreground'>
                        {vm.daily_sessions.timezone}
                        {vm.daily_sessions.active ||
                        vm.daily_sessions.blocked ? (
                          <>
                            {' · '}
                            <ResetAt
                              value={
                                vm.daily_sessions.reset_at_ms ||
                                vm.daily_sessions.reset_at
                              }
                              now={now}
                            />
                            {' 重置'}
                          </>
                        ) : !vm.daily_sessions.enabled ? (
                          ' · 已关闭'
                        ) : null}
                      </div>
                    </div>
                  </Field>
                ) : null}
                {vm.daily_sessions?.hourly_active ? (
                  <Field label='近 1 小时新会话' compact>
                    <div className='space-y-0.5 tabular-nums'>
                      <div
                        className={
                          vm.daily_sessions.hourly_blocked
                            ? 'font-medium text-[color:var(--status-caution)]'
                            : undefined
                        }
                      >
                        {vm.daily_sessions.hourly_used ?? 0} /{' '}
                        {vm.daily_sessions.hourly_limit}
                      </div>
                      <div className='text-[11px] text-muted-foreground'>
                        {vm.daily_sessions.hourly_blocked &&
                        vm.daily_sessions.hourly_release_at_ms ? (
                          <>
                            <ResetAt
                              value={vm.daily_sessions.hourly_release_at_ms}
                              now={now}
                            />
                            {' 释放 1 个'}
                          </>
                        ) : (
                          '滚动 60 分钟'
                        )}
                      </div>
                    </div>
                  </Field>
                ) : null}
                <Field label='5h 重置' compact>
                  <ResetAt value={five?.reset} now={now} />
                </Field>
                <Field label='7d 重置' compact>
                  <ResetAt value={seven?.reset} now={now} />
                </Field>
              </>
            )}
            {isCodexVm(vm) ? (
              <CodexKernelHealthFields health={kernel?.codex_health} />
            ) : (
              <>
                <Field
                  label={vm.resolved_dataplane === 'crag' ? route : 'cli-hop'}
                  compact
                >
                  {rust}
                </Field>
                <Field label='内核' compact>
                  {kernelRouteLabel(
                    vm.resolved_dataplane,
                    vm.resolved_crag_kernel_version
                  )}
                </Field>
                <Field label='拓扑' compact>
                  {topologyLabel(topology)}
                </Field>
                <Field label='遥测' compact>
                  {telemetryStatusLabel(
                    telemetry,
                    telemetryEnabled(vm.seed_policy)
                  )}
                </Field>
              </>
            )}
          </div>
        </div>
      </div>
    </section>
  )
}
