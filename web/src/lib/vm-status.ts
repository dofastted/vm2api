import type { MainPoolKind, PoolAvailabilityState } from '@/types/panel-pools'
import type { Vm } from '@/types/panel-vm'
import type { StatusTone } from '@/types/status'
import { pct } from '@/lib/format'
import { geminiAccountStatus } from '@/lib/gemini-account-status'
import { isPlanHidden } from '@/lib/gemini-plan'
import {
  verdictPrimaryView,
  type VerdictPrimaryView,
} from '@/lib/health-verdict'
import { isCodexVm } from '@/lib/vm-kind'

export const MAIN_POOL_LABELS: Readonly<Record<MainPoolKind, string>> = {
  anthropic: 'Anthropic',
  openai: 'OpenAI',
  google: 'Google',
}

export const MAIN_POOL_ORDER: readonly MainPoolKind[] = [
  'anthropic',
  'openai',
  'google',
]

export function mainPoolOf(vm: Vm): MainPoolKind {
  if (
    vm.main_pool === 'anthropic' ||
    vm.main_pool === 'openai' ||
    vm.main_pool === 'google'
  ) {
    return vm.main_pool
  }
  if (vm.gemini) return 'google'
  return isCodexVm(vm) ? 'openai' : 'anthropic'
}

export const RESTRICT_REASON_LABELS: Readonly<Record<string, string>> = {
  seats_full: '会话占位已满',
  concurrency_full: '同时请求数已满',
  sessions_full: '对话窗口满',
  rpm_full: '每分钟请求数已满',
  kernel_busy: '内核会话槽已满',
  rate_limited_429: '429 限流',
  upstream_overloaded: '上游过载',
  quota_gate_reached: '额度触线',
  quota_7d_exhausted: '7 天额度已用尽',
  new_sessions_blocked: '只接老会话，不开新会话',
  active_hours_rest: '休息时段',
  openai_degraded: '模型降级',
}

export const UNAVAILABLE_REASON_LABELS: Readonly<Record<string, string>> = {
  disabled: '调度关',
  permanent_ban: '账号封禁',
  ban_suspected: '疑似封禁(复核中)',
  auth_dead: '凭证失效',
  offline: '已离线',
  proxy_not_ready: '代理不可用',
  license_invalid: '授权无效',
  hard_fault_cooldown: '故障冷却',
}

export function restrictReasonLabel(reason: string): string {
  return RESTRICT_REASON_LABELS[reason] ?? reason
}

export function unavailableReasonLabel(reason: string): string {
  return UNAVAILABLE_REASON_LABELS[reason] ?? reason
}

function credTextOf(vm: Vm): { text: string; key: string; tone: string } {
  const cred = vm.cred_status
  if (typeof cred === 'string') return { text: cred, key: '', tone: '' }
  return {
    text: String(cred?.text || ''),
    key: String(cred?.key || ''),
    tone: String(cred?.tone || ''),
  }
}

export function windowLimited(status: unknown, utilPct: number): boolean {
  const s = String(status || '').toLowerCase()
  return s === 'rejected' || s === 'rate_limited' || utilPct >= 100
}

function windowWarn(status: unknown, utilPct: number): boolean {
  const s = String(status || '').toLowerCase()
  return s === 'allowed_warning' || s === 'warning' || utilPct >= 85
}

export function fablePlanDenied(
  fb: Record<string, unknown> | undefined
): boolean {
  if (!fb) return false
  if (fb.plan_denied) return true
  const st = Number(fb.status || 0)
  const err = String(fb.error || fb.type || '')
  if (st === 401 || /oauth|authentication/i.test(err)) return false
  return st === 403 || /permission/i.test(err)
}

function probeOlderThanRefresh(vm: Vm): boolean {
  const probeAt = Date.parse(
    String(vm.last_probe?.at || vm.fable?.probed_at || '')
  )
  const refreshedAt = Date.parse(String(vm.refreshed_at || ''))
  return (
    Number.isFinite(probeAt) &&
    Number.isFinite(refreshedAt) &&
    probeAt < refreshedAt
  )
}

/**
 * 控制台 test-chat / 舰队健康探测 走的不是调度 hop。
 * 一次失败不能当成授权吊销或凭证作废。
 */
const TEST_PROBE_SOURCES =
  /^(test-chat|kin-console-test|health-probe|kin-health-probe)$/i

const USAGE_PROBE_SOURCES = new Set([
  'vm-oauth-usage',
  'official-cc-usage',
  'messages-headers',
])

// OpenAI/codex revocations surface as error.code "token_revoked" /
// "Encountered invalidated oauth token for user" — the same grant death
// as Anthropic's "token has been revoked", spelled differently.
const GRANT_DEATH =
  /credential_refresh_failed|oauth_revoked|oauth_invalid_grant|invalid_grant|token_revoked|invalidated oauth token/i

function isTestChatProbe(vm: Vm): boolean {
  return TEST_PROBE_SOURCES.test(String(vm.last_probe?.source || ''))
}

function probeSourceOf(vm: Vm | undefined): string {
  return String(vm?.last_probe?.source || vm?.probe_source || '')
}

/** 官方 /usage 探测成功。 leftover refresh_error 不能盖掉这次结果。 */
function isUsageProbeOk(vm: Vm | undefined): boolean {
  if (!vm?.last_probe || vm.last_probe.ok !== true) return false
  const src = probeSourceOf(vm)
  return !src || USAGE_PROBE_SOURCES.has(src)
}

/** 传输层失败（SOCKS / 缺代理），不是 grant 死亡。PANEL_API：探测失败 = warn。 */
function isTransportProbe(vm: Vm | undefined): boolean {
  if (!vm?.last_probe) return false
  if (vm.last_probe.transport === true) return true
  const blob = [
    vm.last_probe.error,
    vm.worker_credential?.last_error,
    vm.worker_credential?.last_error_class,
  ]
    .filter(Boolean)
    .join(' ')
  return /transport|SOCKS|slot proxy is required|worker_unavailable|ENOENT/i.test(
    blob
  )
}

function probeOverridesGrant(vm: Vm | undefined): boolean {
  if (!vm) return false
  return isTestChatProbe(vm) || isUsageProbeOk(vm) || isTransportProbe(vm)
}

/**
 * 健康探测 / test-chat / 成功的 /usage / 传输失败 把 availability 标成 bad
 * 时，不能当成授权吊销。回落到票面 + last_probe.ok。
 */
function probeTaintedAvailability(vm: Vm | undefined): boolean {
  if (!vm || vm.availability?.key !== 'bad') return false
  if (probeOverridesGrant(vm)) return true
  const reason = String(vm.availability?.reason || '')
  return isTestChatProbe(vm) && GRANT_DEATH.test(reason)
}

function grantRevoked(vm: Vm): boolean {
  if (probeOlderThanRefresh(vm)) return false
  const skipProbe = probeOverridesGrant(vm)
  const bits = [
    skipProbe ? null : vm.last_probe?.error,
    skipProbe ? null : vm.fable?.error,
    vm.schedule_disabled_reason,
    skipProbe ? null : vm.worker_credential?.last_error,
    vm.cooldown_reason,
    isUsageProbeOk(vm) || isTransportProbe(vm) ? null : vm.refresh_error,
    skipProbe && GRANT_DEATH.test(String(vm.availability?.reason || ''))
      ? null
      : vm.availability?.reason,
  ]
  return /access token has been revoked|token has been revoked|token_revoked|invalidated oauth token|oauth_revoked/i.test(
    bits.filter(Boolean).join(' ')
  )
}

/**
 * 授权被吊销 —— 独立于其它一切状态的终态。
 *
 * 必须先于 `availability.key` 的任何分支判断：后端会把一个已吊销的槽同时标成
 * `off`（运维关了调度）或 `quota`，照 key 判就会显示成「调度关」，把真正的
 * 死因盖掉。吊销不是「暂时不可调度」，是这张票再也打不通了，只能换票。
 * 对齐 index.html:2989 / 3007 的判定位置。
 */
export function vmRevoked(vm: Vm | undefined): boolean {
  if (!vm) return false
  return (
    grantRevoked(vm) ||
    (vm.availability?.reason === 'oauth_revoked' && !probeOverridesGrant(vm))
  )
}

/**
 * 票已经废了：摘调度原因或 refresh_error 是 grant death。
 * leftover /usage 成功只能救「还在池里」的槽；已经 oauth_invalid_grant 摘池的
 * 不能被 9 天前的探测绿点画成「调度关」或「可用」。
 */
function parkedGrantDeath(vm: Vm | undefined): boolean {
  if (!vm?.has_token) return false
  const blob = `${vm.schedule_disabled_reason || ''} ${vm.refresh_error || ''}`
  if (!GRANT_DEATH.test(blob)) return false
  if (
    isTransportProbe(vm) &&
    !GRANT_DEATH.test(String(vm.schedule_disabled_reason || ''))
  ) {
    return false
  }
  if (vm.schedulable !== false && (isUsageProbeOk(vm) || isTestChatProbe(vm))) {
    return false
  }
  return true
}

function invalidCredTone(vm: Vm | undefined): StatusTone {
  const revoked = vmRevoked(vm)
  return {
    cls: 'bad',
    key: revoked ? 'revoke' : 'bad',
    text: revoked ? '已吊销' : '无效凭证',
    label: revoked ? '已吊销' : '无效凭证',
  }
}

function ticketExpiredDead(vm: Vm): boolean {
  return credExpiry(vm).cls === 'bad' && !vm.has_refresh
}

/** SIWC 槽只有「已上号」和「要重新授权」两种状态，都不参与调度。 */
export function siwcTone(vm: Vm | undefined): StatusTone | null {
  if (!vm?.siwc) return null
  const [key, text, cls] =
    vm.siwc.refresh_error === 'reauth_required'
      ? (['bad', 'SIWC · 需重新授权', 'bad'] as const)
      : (['off', 'SIWC · 已上号，不参与调度', 'off'] as const)
  return { key, text, label: text, cls }
}

function transportFailTone(): StatusTone {
  return { cls: 'caution', key: 'caution', text: '探测失败', label: '探测失败' }
}

export function credExpiry(vm: Vm): StatusTone & { ms: number | null } {
  // access token 一小时到期，用时再刷新；只有授权失效才算凭证坏了。
  if (vm.siwc)
    return vm.siwc.refresh_error === 'reauth_required'
      ? { cls: 'bad', key: 'bad', text: '需重新授权', ms: null }
      : { cls: 'ok', key: 'ok', text: '有效', ms: null }
  if (!vm.has_token)
    return { cls: 'none', key: 'none', text: '无凭证', ms: null }
  const worker = vm.worker_credential || {}
  const raw = worker.expires_at || vm.expires_at
  const ms = typeof raw === 'number' ? raw : Date.parse(String(raw || ''))
  if (!Number.isFinite(ms))
    return { cls: 'ok', key: 'ok', text: '有效', ms: null }
  const left = ms - Date.now()
  if (left <= 0) return { cls: 'bad', key: 'bad', text: '已过期', ms }
  if (left < 60 * 60 * 1000)
    return { cls: 'caution', key: 'caution', text: '即将过期', ms }
  return { cls: 'ok', key: 'ok', text: '有效', ms }
}

/**
 * Claude 单元熔断的展示态。closed 返回 null。
 * open 到期但还没人来探测时，后端 view 已折算成 half_open。
 */
export function vmCircuit(
  vm: Vm | undefined,
  now = Date.now()
): {
  state: 'open' | 'half_open'
  failures: number
  threshold: number
  until: number | null
  left: number
} | null {
  const c = vm?.circuit
  if (!c || c.state === 'closed') return null
  const until = c.state === 'open' ? Number(c.open_until || 0) || null : null
  if (c.state === 'open' && until && until <= now) {
    return {
      state: 'half_open',
      failures: c.failures,
      threshold: c.threshold,
      until: null,
      left: 0,
    }
  }
  return {
    state: c.state,
    failures: c.failures,
    threshold: c.threshold,
    until,
    left: until ? until - now : 0,
  }
}

export function vmCircuitTitle(vm: Vm | undefined, now = Date.now()): string {
  const c = vmCircuit(vm, now)
  if (!c) return '熔断关闭'
  if (c.state === 'half_open')
    return '熔断半开 · 下一个请求作为探测，成功即恢复'
  const sec = Math.max(1, Math.ceil(c.left / 1000))
  return `熔断中 · 连续 ${c.failures}/${c.threshold} 次 400/403/5xx · ${sec}s 后放行探测`
}

function circuitTone(vm: Vm | undefined): StatusTone | null {
  const c = vmCircuit(vm)
  if (!c) return null
  return c.state === 'open'
    ? { key: 'circuit', text: '熔断中', cls: 'bad' }
    : { key: 'circuit', text: '熔断探测', cls: 'caution' }
}

export function vmCooldown(
  vm: Vm
): { until: number; reason: string; left: number } | null {
  const until = Number(vm.cooldown_until || 0)
  if (!until || until <= Date.now()) return null
  return {
    until,
    reason: String(vm.cooldown_reason || ''),
    left: until - Date.now(),
  }
}

export type VmSessionOccupancy = {
  kind: 'claude' | 'codex' | 'gemini'
  used: number | null
  /** null 表示不限（如 OpenAI 全局 max_sessions = 0） */
  max: number | null
  sessions: NonNullable<Vm['seat_sessions']>
  isFull: boolean
  label: string
}

/** 统一投影三平台（Claude / OpenAI / Gemini）的会话占位/占用视图（SSOT）。 */
export function vmSessionOccupancy(vm: Vm): VmSessionOccupancy | null {
  if (vm.gemini) {
    if (vm.seats_max == null) return null
    const max = Number(vm.seats_max)
    const used = vm.seats_used == null ? null : Number(vm.seats_used) || 0
    return {
      kind: 'gemini',
      used,
      max,
      sessions: [],
      isFull: used != null && max > 0 && used >= max,
      label: '在途请求',
    }
  }
  if (isCodexVm(vm)) {
    const used =
      vm.online_sessions ??
      (Number(vm.sessions?.active ?? vm.session_active ?? 0) || 0)
    const rawMax =
      Number(vm.sessions?.max ?? vm.session_max ?? vm.max_sessions ?? 0) || 0
    const max = rawMax > 0 ? rawMax : null
    const items = Array.isArray(vm.sessions?.items) ? vm.sessions.items : []
    const sessions =
      vm.online_sessions == null || vm.held_sessions == null
        ? items
        : items.filter(
            (seat) =>
              seat.state === 'active' ||
              Number(seat.inflight) > 0 ||
              Number(seat.subagents_running) > 0 ||
              Number(seat.subagents_queued) > 0 ||
              (seat.state === 'held' && Number(vm.held_sessions) > 0)
          )
    return {
      kind: 'codex',
      used,
      max,
      sessions,
      isFull: max != null && used >= max,
      label: '会话占用',
    }
  }
  if (vm.seats_max == null) return null
  const used = Number(vm.seats_used) || 0
  const max = Number(vm.seats_max)
  return {
    kind: 'claude',
    used,
    max,
    sessions: Array.isArray(vm.seat_sessions) ? vm.seat_sessions : [],
    isFull: max > 0 && used >= max,
    label: '会话占位',
  }
}

export function sessionBreakdown(vm: Vm): string {
  const total = vmSessionOccupancy(vm)?.used
  if (
    vm.online_sessions == null ||
    vm.held_sessions == null ||
    (total && vm.online_sessions === 0 && vm.held_sessions === 0)
  ) {
    return total == null ? '' : `占用 ${total}`
  }
  return `在线 ${vm.online_sessions} · 保留中 ${vm.held_sessions}`
}

type RequestLimit = Pick<Vm, 'max_concurrency' | 'effective_max_concurrency'>

/** 调度器现在执行的同时请求数上限；0 表示不限或没有上报。 */
export function requestLimit(vm: RequestLimit): number {
  return Number(vm.effective_max_concurrency || vm.max_concurrency) || 0
}

/** 运行中的内核接不了设置的那么多请求时，说明差多少。 */
export function requestLimitNote(vm: RequestLimit): string {
  const now = requestLimit(vm)
  return now < Number(vm.max_concurrency)
    ? `设置为 ${vm.max_concurrency}，运行中的内核现在最多 ${now}`
    : ''
}

/** `occupied` 的会话只有排队的请求，不占位。 */
export function seatStateLabel(state: string): string {
  if (state === 'active') return '在线'
  return state === 'held' ? '保留中' : '排队中'
}

/** Claude / OpenAI / Gemini 会话占位悬浮说明。 */
export function seatTitle(vm: Vm): string {
  if (vm.gemini)
    return `控制面当前在途请求 ${vm.seats_used ?? '未知'}/${vm.seats_max ?? '未知'}（单账号并发上限；不含直连分流请求）`
  const occ = vmSessionOccupancy(vm)
  const queued = Number(vm.queue_depth) || 0
  if (occ?.kind === 'codex') {
    const used = occ.used ?? 0
    const capText = occ.max != null ? String(occ.max) : '不限'
    const inflight = Number(vm.inflight) || 0
    const parts = [
      `会话占用 ${used}/${capText}`,
      `请求中 ${inflight}/${requestLimit(vm) || '不限'}`,
    ]
    if (occ.sessions.length) {
      const labels = occ.sessions
        .slice()
        .sort((a, b) => Number(a.index) - Number(b.index))
        .map((seat) => {
          const id = String(seat.session_id || '')
          const short =
            id.length > 13 ? `${id.slice(0, 8)}…${id.slice(-4)}` : id
          const reqCount = Number(seat.inflight) || 0
          const state =
            reqCount > 1
              ? `在线 ×${reqCount}`
              : seatStateLabel(reqCount > 0 ? 'active' : seat.state)
          return `#${Number(seat.index)} ${short || '—'} ${state}`
        })
      parts.push(labels.join(' · '))
    }
    if (queued) parts.push(`排队 ${queued}`)
    return [...parts, sessionBreakdown(vm)].filter(Boolean).join(' · ')
  }
  const used = Number(vm.seats_used) || 0
  const parts = [`会话占位 ${used}/${Number(vm.seats_max) || 0}`]
  const sessions = Array.isArray(vm.seat_sessions) ? vm.seat_sessions : []
  if (sessions.length) {
    const labels = sessions
      .slice()
      .sort((a, b) => Number(a.index) - Number(b.index))
      .map((seat) => {
        const id = String(seat.session_id || '')
        const short = id.length > 13 ? `${id.slice(0, 8)}…${id.slice(-4)}` : id
        const state = seatStateLabel(seat.state)
        const children =
          seat.subagents_max == null
            ? ''
            : ` 子代理 ${seat.subagents_running ?? 0}/${seat.subagents_max} 排队 ${seat.subagents_queued ?? 0}`
        return `#${Number(seat.index)} ${short || '—'} ${state}${children}`
      })
    parts.push(labels.join(' · '))
  }
  if (queued) parts.push(`排队 ${queued}`)
  return [...parts, sessionBreakdown(vm)].filter(Boolean).join(' · ')
}

/**
 * 这台 VM 正在处理的请求数。
 * 有逐席 session 时只加总正在请求的会话占位（`active`，或 `inflight > 0`）。
 * 重启交接的 `held` 不算。`inflight` 为 0 但状态已是 active 时记 1。
 * 没有逐席明细（Codex）才回退 VM 级 `inflight`。
 * `session_active` 是空闲对话窗口，不能当成请求中。
 */
export function vmRequestingCount(
  vm: Pick<Vm, 'seat_sessions' | 'inflight'>
): number {
  if (!Array.isArray(vm.seat_sessions)) return Number(vm.inflight) || 0
  let total = 0
  for (const seat of vm.seat_sessions) {
    const inflight = Number(seat.inflight) || 0
    if (inflight > 0) total += inflight
    else if (seat.state === 'active' && !seat.subagents_running) total += 1
  }
  return total
}

export function vmCooldownTitle(vm: Vm): string {
  const cool = vmCooldown(vm)
  if (!cool) return '无冷却'
  const sec = Math.max(1, Math.ceil(cool.left / 1000))
  const wait = sec < 60 ? `${sec}s` : `${Math.ceil(sec / 60)}m`
  return `冷却中 ${wait}${cool.reason ? ` · ${cool.reason}` : ''}`
}

function enforcedVerdictView(vm: Vm | undefined): VerdictPrimaryView | null {
  if (vm?.gemini || vm?.health_mode !== 'enforce' || !vm.health_verdict)
    return null
  const view = verdictPrimaryView(vm.health_verdict)
  // The credential verdict may be healthy while plan telemetry blocks every turn.
  const weekly = codexWeeklyRestriction(vm)
  if (view.availability === 'available' && weekly) {
    return {
      availability: 'available',
      restricted: true,
      tone: weekly,
      badgeText: weekly.text,
    }
  }
  return view
}

export function codexWeeklyRestriction(vm: Vm): StatusTone | null {
  if (!isCodexVm(vm) || !vm.restrict_reasons?.includes('quota_7d_exhausted'))
    return null
  const label = restrictReasonLabel('quota_7d_exhausted')
  return { key: 'quota_exhausted', text: label, label, cls: 'warn' }
}

function enforcedBlockedTone(vm: Vm, v: VerdictPrimaryView): StatusTone | null {
  if (v.availability === 'unavailable') return v.tone
  if (!vm.has_token && !vm.gemini) {
    return { key: 'none', text: '无凭证', cls: 'none' }
  }
  if (vm.schedule_state === 'off' || vm.schedulable === false) {
    return { key: 'off', text: '调度关', cls: 'off' }
  }
  return null
}

export function accountStatus(vm: Vm | undefined): StatusTone {
  const siwc = siwcTone(vm)
  if (siwc) return siwc
  const v = enforcedVerdictView(vm)
  if (v && vm) {
    const blocked = enforcedBlockedTone(vm, v)
    if (blocked) return { ...blocked, label: blocked.text }
    return v.restricted
      ? v.tone
      : { key: 'pool', text: '可用', label: '可用', cls: 'ok' }
  }
  if (vm?.gemini)
    return geminiAccountStatus(vm.gemini, vm.unschedulable_text).tone
  if (parkedGrantDeath(vm) || vmRevoked(vm)) return invalidCredTone(vm)
  const unschedulable = unschedulableTone(vm)
  if (unschedulable) return { ...unschedulable, label: unschedulable.text }
  const restricted = restrictionTone(vm)
  if (restricted) return { ...restricted, label: restricted.text }

  if (vm?.availability?.key && !probeTaintedAvailability(vm)) {
    const a = vm.availability
    // 8 个 key 的完整映射，对齐 index.html 的 accountStatus。
    const fallback: Record<typeof a.key, string> = {
      none: '无凭证',
      ok: '可用',
      off: '调度关',
      cool: '冷却中',
      quota: '额度限制',
      drain: '临近闸线',
      bad: '无效凭证',
      rest: '休息时段',
    }
    // 与 poolStatus 同口径：off 只表达调度意图，凭证死活先于它判。
    if (a.key === 'off') {
      if (!vm.has_token)
        return { cls: 'none', key: 'none', text: '无凭证', label: '无凭证' }
      if (ticketExpiredDead(vm))
        return { cls: 'bad', key: 'bad', text: '已过期', label: '已过期' }
    }
    const cls =
      a.key === 'ok'
        ? 'ok'
        : a.key === 'quota'
          ? 'warn'
          : a.key === 'cool' || a.key === 'drain' || a.key === 'rest'
            ? 'caution'
            : a.key === 'off'
              ? 'off'
              : a.key === 'none'
                ? 'none'
                : 'bad'
    const text = a.text || fallback[a.key]
    return { cls, key: a.key, text, label: text }
  }
  if (!vm?.has_token) return { cls: 'none', key: 'none', text: '无凭证' }
  if (vmCooldown(vm)) return { cls: 'caution', key: 'caution', text: '冷却中' }
  const fb = vm.fable || {}
  const exp = credExpiry(vm)
  if (
    fb.banned &&
    !fablePlanDenied(fb) &&
    exp.cls !== 'ok' &&
    exp.cls !== 'caution'
  ) {
    return { cls: 'bad', key: 'bad', text: '已吊销' }
  }
  if (ticketExpiredDead(vm)) return { cls: 'bad', key: 'bad', text: '已过期' }
  const u5 = pct(vm.utilization_5h)
  const u7 = pct(vm.utilization_7d)
  if (windowLimited(vm.status_5h, u5))
    return { cls: 'warn', key: 'warn', text: '5h 限制' }
  if (windowLimited(vm.status_7d, u7))
    return { cls: 'warn', key: 'warn', text: '7d 限制' }
  const split = vm.weekly_split
  if (split?.enabled && split.mode === 'fable_only') {
    return { cls: 'warn', key: 'warn', text: '普通限制' }
  }
  const cred = credTextOf(vm)
  const staleRevoke = probeOlderThanRefresh(vm)
  const fableOnly = /Fable/.test(cred.text)
  // leftover 无效凭证 / 探测失败 不能盖掉活票或传输层失败。
  if (!fableOnly && !staleRevoke && !probeOverridesGrant(vm)) {
    if (cred.key === 'bad' || cred.tone === 'bad') {
      return { cls: 'bad', key: 'bad', text: cred.text || '无效凭证' }
    }
    if (/不可用/.test(cred.text))
      return { cls: 'bad', key: 'bad', text: cred.text }
    if (
      /冷却|限制/.test(cred.text) &&
      (windowLimited(vm.status_5h, u5) || windowLimited(vm.status_7d, u7))
    ) {
      return { cls: 'warn', key: 'warn', text: cred.text }
    }
  }
  if (isTransportProbe(vm) && !isUsageProbeOk(vm)) return transportFailTone()
  if (windowWarn(vm.status_5h, u5) || vm.near_limit) {
    return { cls: 'caution', key: 'caution', text: '5h 警告' }
  }
  if (windowWarn(vm.status_7d, u7))
    return { cls: 'caution', key: 'caution', text: '7d 警告' }
  if (!fableOnly) {
    if (
      /警告|探测失败/.test(cred.text) ||
      (cred.key === 'warn' && !/限制|冷却/.test(cred.text))
    ) {
      return { cls: 'caution', key: 'caution', text: cred.text || '警告' }
    }
    if (/限制|冷却/.test(cred.text) || cred.key === 'warn') {
      const soft =
        u5 < 100 &&
        !windowLimited(vm.status_5h, u5) &&
        u7 < 100 &&
        !windowLimited(vm.status_7d, u7)
      if (soft && /5h|7d/.test(cred.text)) {
        return {
          cls: 'caution',
          key: 'caution',
          text: cred.text.replace('限制', '警告'),
        }
      }
      return { cls: 'warn', key: 'warn', text: cred.text }
    }
  }
  return { cls: 'ok', key: 'ok', text: '可用' }
}

/**
 * 凭证有效性：**只**回答「这张票还能不能打通 Anthropic」，不掺调度意图。
 *
 * 与 `accountStatus` 的区别只在 `off` 一档。后端把「运维手动关调度」也编进
 * `availability.key='off'`，于是卡片上一个被主动关掉的健康号会显示成「调度关」
 * —— 但调度开关就在同一行右侧，这个格子重复了它，还盖掉了真正该看的凭证状态。
 * 这里把 `off` 拆掉：调度开关自己说调度，这个格子只说凭证。
 *
 * 关调度时后端不再提供额度/冷却明细，所以只能落到「凭证有效 / 已过期 /
 * 即将过期」几档（由过期时间判定），不猜额度。吊销更早一步就被
 * `accountStatus` 的 revoke 分支截走了，不会走到这里。
 */
export function credentialStatus(vm: Vm | undefined): StatusTone {
  if (vm?.gemini) return geminiAccountStatus(vm.gemini).authorization
  if (vm?.siwc) return credExpiry(vm)
  const base = accountStatus(vm)
  // 休息时段同理是调度意图（排班），不是凭证状态。
  if (base.key !== 'off' && base.key !== 'rest') return base
  if (!vm?.has_token) return { cls: 'none', key: 'none', text: '无凭证' }
  const exp = credExpiry(vm)
  if (exp.cls === 'bad') return { cls: 'bad', key: 'bad', text: '已过期' }
  if (exp.cls === 'caution')
    return { cls: 'caution', key: 'caution', text: '即将过期' }
  return { cls: 'ok', key: 'ok', text: '凭证有效' }
}

function leftoverQuotaOff(vm: Vm | undefined): boolean {
  if (!vm || vm.schedulable !== false || vm.schedule_manual === true)
    return false
  return /^quota_\d+[mhd]/.test(String(vm.schedule_disabled_reason || ''))
}

function rawRestrictedSchedule(vm: Vm | undefined): boolean {
  if (!vm) return false
  if (vm.availability_state === 'unavailable') return false
  return (
    vm.restricted === true ||
    (vm.restrict_reasons?.length ?? 0) > 0 ||
    vm.schedule_state === 'restricted' ||
    leftoverQuotaOff(vm)
  )
}

/**
 * 顶层二态（可用 / 不可用）：
 * 受限（会话占位已满 / 429 / 额度触线 / 只接老会话 / 休息时段 / 冷却 / 熔断）保留在「可用」内自动沉底；
 * 仅停用、无凭证、死票、不可调度归「不可用」。
 */
export function availabilityStateOf(vm: Vm | undefined): PoolAvailabilityState {
  if (!vm || vm.siwc) return 'unavailable'
  const v = enforcedVerdictView(vm)
  if (v) {
    if (v.availability === 'unavailable') return 'unavailable'
    if (!vm.has_token && !vm.gemini) return 'unavailable'
    if (vm.schedule_state === 'off' || vm.schedulable === false)
      return 'unavailable'
    return 'available'
  }
  if (
    vm.availability_state === 'available' ||
    vm.availability_state === 'unavailable'
  ) {
    return vm.availability_state
  }
  if (vm.gemini) {
    return geminiAccountStatus(vm.gemini, vm.unschedulable_text).availability
  }
  const k = poolStatus(vm).key
  if (
    k === 'revoke' ||
    k === 'bad' ||
    k === 'unschedulable' ||
    k === 'off' ||
    k === 'none'
  ) {
    return 'unavailable'
  }
  return 'available'
}

/** 受限标记：仅在「可用」内成立（不可用恒为 false），用于自动沉底与展示受限原因标签。 */
export function isRestrictedSchedule(vm: Vm | undefined): boolean {
  if (!vm || availabilityStateOf(vm) === 'unavailable') return false
  const v = enforcedVerdictView(vm)
  if (v) return v.restricted || seatsFullTone(vm) != null
  if (vm.gemini) {
    return (
      vm.restricted === true ||
      (vm.restrict_reasons?.length ?? 0) > 0 ||
      geminiAccountStatus(vm.gemini, vm.unschedulable_text).restricted
    )
  }
  if (rawRestrictedSchedule(vm)) return true
  if (seatsFullTone(vm) != null) return true
  const status = poolStatus(vm)
  const k = status.key
  if (
    k === 'cool' ||
    k === 'rest' ||
    k === 'circuit' ||
    k === 'daily_session' ||
    k === 'drain' ||
    k === 'seats' ||
    k === 'quota_exhausted' ||
    k === 'kernel_fault'
  ) {
    return true
  }
  if (k === 'quota' && !/警告/.test(String(status.text || ''))) return true
  return false
}

export const isVmRestricted = isRestrictedSchedule

export function restrictionBadgeText(vm: Vm | undefined): string | null {
  if (!vm || !isRestrictedSchedule(vm)) return null
  const v = enforcedVerdictView(vm)
  if (v) {
    if (v.badgeText) return v.badgeText
    return seatsFullTone(vm)?.text ?? null
  }
  const weekly = codexWeeklyRestriction(vm)
  if (weekly) return weekly.text
  if (vm.restriction_text?.trim()) return vm.restriction_text.trim()
  if (vm.gemini) {
    const g = geminiAccountStatus(vm.gemini, vm.unschedulable_text)
    if (g.restrictReason) return g.restrictReason
  }
  const tone = restrictionTone(vm) || seatsFullTone(vm)
  if (tone?.text) return tone.text
  if (vm.restrict_reasons?.length) {
    return vm.restrict_reasons.map(restrictReasonLabel).join(' / ')
  }
  const st = poolStatus(vm)
  if (st.key !== 'pool' && st.text) return st.text
  return '受限'
}

export const warmupPhaseLabel = {
  warming: '预热中',
  paused: '预热暂停',
  abnormal: '预热异常',
} satisfies Record<NonNullable<Vm['warmup']>['phase'], string>

export type ScheduleStateLabel = '可用' | '不可用'

export function scheduleStateLabel(vm: Vm | undefined): ScheduleStateLabel {
  return availabilityStateOf(vm) === 'available' ? '可用' : '不可用'
}

/**
 * 不可调度：确定性错误（凭证失效、组织禁用、代理 / 启动失败、熔断升级），
 * 只能人工「调度开」或修复动作开回。文案取后端归因表。
 */
export function unschedulableTone(vm: Vm | undefined): StatusTone | null {
  if (vm?.schedule_state !== 'unschedulable') return null
  // 从没导入过凭证的库存槽仍归「未使用」，不算出错。
  if (vm.unschedulable_reason === 'no_credential' && !vm.has_token) return null
  const why = vm.unschedulable_text || vm.unschedulable_reason || '错误'
  return { key: 'unschedulable', text: `不可调度 · ${why}`, cls: 'bad' }
}

export function restrictionUntilOf(vm: Vm | undefined): number | null {
  if (!vm) return null
  const until = Number(vm.restriction_until || 0)
  if (until > 0) return until
  const cool = Number(vm.cooldown_until || 0)
  return cool > 0 ? cool : null
}

/** 详情冷却格与限制态共用同一套文案，不另起一套冷却系统。 */
export function restrictionCopy(vm: Vm | undefined): string {
  if (!vm) return '无限制'
  const unschedulable = unschedulableTone(vm)
  if (unschedulable) {
    const detail = vm.unschedulable_detail || {}
    const message = String(detail.message || detail.raw || '').trim()
    return message ? `${unschedulable.text}：${message}` : unschedulable.text
  }
  const restricted = restrictionTone(vm)
  if (restricted) return restricted.text
  if (vmCooldown(vm)) return restrictionLabel(vm, '冷却中')
  return '无限制'
}

function restrictionLabel(vm: Vm, fallback: string): string {
  if (vm.restriction_text) return vm.restriction_text
  const raw = String(vm.availability?.text || '').trim()
  const availKey = vm.availability?.key
  if (
    raw &&
    raw !== '调度关' &&
    raw !== '可用' &&
    raw !== '在池' &&
    availKey !== 'off' &&
    availKey !== 'ok'
  ) {
    return raw
  }
  const reason = String(
    vm.restriction_reason ||
      vm.availability?.reason ||
      vm.schedule_disabled_reason ||
      ''
  )
  if (/quota_5h/.test(reason)) return '5h 限制'
  if (/quota_7d/.test(reason)) return '7d 限制'
  const customQuota = reason.match(/quota_(\d+[mhd])/)
  if (customQuota) return `${customQuota[1]} 限制`
  return fallback
}

function restrictionTone(vm: Vm | undefined): StatusTone | null {
  if (!vm) return null
  const weekly = codexWeeklyRestriction(vm)
  if (weekly) return weekly
  if (rawRestrictedSchedule(vm)) {
    const reasons = vm.restrict_reasons || []
    const reason = String(
      vm.restriction_reason || vm.availability?.reason || reasons[0] || ''
    )
    // 只拦新会话（每日 / 每小时新会话上限 / 会话占位已满 / 窗口已满 / 临近闸线）：已入座会话照常在跑。
    if (
      vm.restriction_scope === 'new_session' ||
      reasons.includes('new_sessions_blocked')
    ) {
      if (/daily_session|hourly_session/.test(reason)) {
        return {
          key: 'daily_session',
          text: restrictionLabel(
            vm,
            /hourly_session/.test(reason)
              ? '近 1 小时新会话上限'
              : '今日新会话上限'
          ),
          cls: 'caution',
        }
      }
      return {
        key: /draining|new_sessions_blocked/.test(reason) ? 'drain' : 'seats',
        text: restrictionLabel(
          vm,
          reasons.includes('new_sessions_blocked')
            ? '只接老会话，不开新会话'
            : '会话占位已满'
        ),
        cls: 'caution',
      }
    }
    if (/^circuit_/.test(reason)) {
      return {
        key: 'circuit',
        text: restrictionLabel(vm, '熔断中'),
        cls: 'bad',
      }
    }
    // 内核故障（自动恢复预算耗尽）不是额度问题：用红色与「额度限制」区分，
    // 提示运维去详情页诊断，而不是等窗口重置。
    if (/^kernel_faulted$/.test(reason)) {
      return {
        key: 'kernel_fault',
        text: restrictionLabel(vm, '内核故障'),
        cls: 'bad',
      }
    }
    // 休息时段是操作员排班，不是上游冷却：单独成态，别引人去点「清冷却」。
    if (
      vm.availability?.key === 'rest' ||
      /rest_period|active_hours_rest/.test(reason) ||
      reasons.includes('active_hours_rest')
    ) {
      return {
        key: 'rest',
        text: restrictionLabel(vm, '休息时段'),
        cls: 'caution',
      }
    }
    // 上游过载（529 / no capacity 503）是供应侧问题，不是账号 429：单独成态，别引人去查账号。
    if (reasons.includes('upstream_overloaded')) {
      return {
        key: 'cool',
        text: restrictionLabel(vm, '上游过载'),
        cls: 'caution',
      }
    }
    if (
      vm.availability?.key === 'cool' ||
      /cool|rate_limited|account_quota/i.test(reason) ||
      reasons.includes('rate_limited_429')
    ) {
      return {
        key: 'cool',
        text: restrictionLabel(
          vm,
          reasons.includes('rate_limited_429') ? '429 限流' : '冷却中'
        ),
        cls: 'caution',
      }
    }
    // 饱和拆分后的多码组合：槽级硬阻塞（并发/内核/RPM）优先于 new-session 限制
    // （会话占位/对话窗口）——vm-24 假「席位满」的教训就是 kernel_busy 被排在
    // seats_full 后面显示。单因时各自的文案不变。
    if (reasons.includes('concurrency_full')) {
      return {
        key: 'concurrency',
        text: restrictionLabel(vm, '同时请求数已满'),
        cls: 'caution',
      }
    }
    if (reasons.includes('kernel_busy')) {
      return {
        key: 'kernel_busy',
        text: restrictionLabel(vm, '内核会话槽已满'),
        cls: 'caution',
      }
    }
    if (reasons.includes('rpm_full')) {
      return {
        key: 'rpm',
        text: restrictionLabel(vm, '每分钟请求数已满'),
        cls: 'caution',
      }
    }
    if (
      reasons.includes('seats_full') &&
      !reasons.includes('quota_gate_reached')
    ) {
      return {
        key: 'seats',
        text: restrictionLabel(vm, isCodexVm(vm) ? '窗口已满' : '会话占位已满'),
        cls: 'caution',
      }
    }
    if (reasons.includes('sessions_full')) {
      return {
        key: 'sessions',
        text: restrictionLabel(vm, '对话窗口满'),
        cls: 'caution',
      }
    }
    return {
      key: 'quota',
      text: restrictionLabel(
        vm,
        reasons.includes('quota_gate_reached') ? '额度触线' : '额度限制'
      ),
      cls: 'warn',
    }
  }
  return null
}

/** 会话占位全占：新设备会排队，但这台 VM 照常在调度，不是受限。 */
function seatsFullTone(vm: Vm | undefined): StatusTone | null {
  if (!vm || vm.seats_max == null) return null
  const max = Number(vm.seats_max) || 0
  if (max <= 0 || (Number(vm.seats_used) || 0) < max) return null
  return { key: 'seats', text: '会话占位已满', cls: 'caution' }
}

/**
 * 状态优先级：吊销/废票 → 不可调度 → 受限（额度 / 门禁 → 熔断 → 冷却 →
 * 临近闸线 → 会话占位已满，后端 `resolveSlotState` 已排好）→ 调度关 → 其余。
 * 受限、不可调度与调度关互斥（后端先判调度关）。
 */
export function poolStatus(vm: Vm | undefined): StatusTone {
  const siwc = siwcTone(vm)
  if (siwc) return siwc
  const v = enforcedVerdictView(vm)
  if (v && vm) {
    const blocked = enforcedBlockedTone(vm, v)
    if (blocked) return blocked
    return v.restricted
      ? v.tone
      : seatsFullTone(vm) || { key: 'pool', text: '在池', cls: 'ok' }
  }
  if (vm?.gemini)
    return geminiAccountStatus(vm.gemini, vm.unschedulable_text).tone
  // 吊销 / 废票先判：它可能同时带着 off / quota 的 availability.key，照 key
  // 判会显示成「调度关」，把真正的死因盖掉。
  if (parkedGrantDeath(vm) || vmRevoked(vm)) return invalidCredTone(vm)
  const unschedulable = unschedulableTone(vm)
  if (unschedulable) return unschedulable
  const restricted = restrictionTone(vm)
  if (restricted) return restricted
  // 调度关优先于熔断：操作员关掉的槽不显示熔断。
  if (vm?.schedule_state !== 'off') {
    const circuit = circuitTone(vm)
    if (circuit) return circuit
  }
  if (vm?.schedule_state === 'off') {
    if (!vm.has_token) return { key: 'none', text: '无凭证', cls: 'none' }
    if (ticketExpiredDead(vm)) return { key: 'bad', text: '已过期', cls: 'bad' }
    return { key: 'off', text: '调度关', cls: 'off' }
  }

  if (vm?.availability?.key && !probeTaintedAvailability(vm)) {
    const a = vm.availability
    if (a.key === 'none')
      return { key: 'none', text: a.text || '无凭证', cls: 'none' }
    if (a.key === 'bad')
      return { key: 'bad', text: a.text || '无效凭证', cls: 'bad' }
    // 后端把「运维关调度」也编成 off，于是一台票已经废了的槽会显示成「调度关」，
    // 混在关闭调用里等着被人当好号重新打开。off 只该表达调度意图，凭证死活
    // 先于它判：没票 → 未使用，过期 → 无效凭证，其余才是真正的「调度关」。
    if (a.key === 'off') {
      if (!vm.has_token) return { key: 'none', text: '无凭证', cls: 'none' }
      if (ticketExpiredDead(vm))
        return { key: 'bad', text: '已过期', cls: 'bad' }
      return { key: 'off', text: a.text || '调度关', cls: 'off' }
    }
    if (a.key === 'quota') {
      return { key: 'quota', text: a.text || '额度限制', cls: 'warn' }
    }
    if (a.key === 'rest')
      return { key: 'rest', text: a.text || '休息时段', cls: 'caution' }
    if (a.key === 'cool' || vmCooldown(vm))
      return { key: 'cool', text: a.text || '冷却中', cls: 'caution' }
    if (a.key === 'drain')
      return { key: 'drain', text: a.text || '临近闸线', cls: 'caution' }
    if (!a.usable) return { key: 'bad', text: a.text || '无效凭证', cls: 'bad' }
    return (
      seatsFullTone(vm) || { key: 'pool', text: a.text || '可用', cls: 'ok' }
    )
  }
  if (!vm?.has_token) return { key: 'none', text: '无凭证', cls: 'none' }
  const fb = vm.fable || {}
  const exp = credExpiry(vm)
  if (
    fb.banned &&
    !fablePlanDenied(fb) &&
    exp.cls !== 'ok' &&
    exp.cls !== 'caution'
  ) {
    return { key: 'bad', text: '已吊销', cls: 'bad' }
  }
  // 过期无 refresh 才是死票。有 refresh 时 leftover 过期 access 仍可刷。
  if (ticketExpiredDead(vm)) return { key: 'bad', text: '已过期', cls: 'bad' }
  if (vm.schedulable === false)
    return { key: 'off', text: '调度关', cls: 'off' }
  if (vmCooldown(vm)) return { key: 'cool', text: '冷却中', cls: 'caution' }
  const u5 = pct(vm.utilization_5h)
  const u7 = pct(vm.utilization_7d)
  if (windowLimited(vm.status_5h, u5))
    return { key: 'quota', text: '5h 限制', cls: 'warn' }
  if (windowLimited(vm.status_7d, u7))
    return { key: 'quota', text: '7d 限制', cls: 'warn' }
  const split = vm.weekly_split
  if (split?.enabled && split.mode === 'fable_only') {
    return { key: 'quota', text: '普通限制', cls: 'warn' }
  }
  if (windowWarn(vm.status_5h, u5) || vm.near_limit) {
    return { key: 'quota', text: '5h 警告', cls: 'caution' }
  }
  if (windowWarn(vm.status_7d, u7))
    return { key: 'quota', text: '7d 警告', cls: 'caution' }
  if (isTransportProbe(vm) && !isUsageProbeOk(vm)) return transportFailTone()
  return seatsFullTone(vm) || { key: 'pool', text: '在池', cls: 'ok' }
}

/**
 * 可用账号口径（运营确认）：**凭证有效 = 可用**。
 * revoke / 过期 / 无效凭证不算；调度关但凭证有效的槽照算——关调度是
 * 运维意图，不是凭证死活。直接复用 `credentialStatus`：它对 off 槽
 * 会先查过期（如 vm-01 票已过期 → bad），对其余槽走 accountStatus
 * 完整判定链（revoke 先于一切）。号池额度卡与本口径共用同一谓词。
 */
export function accountUsable(vm: Vm | undefined): boolean {
  // Gemini host evidence does not establish generic pool availability.
  if (vm?.gemini) return false
  return Boolean(vm?.has_token) && credentialStatus(vm).cls !== 'bad'
}

export function vmRunning(vm: Vm | undefined): boolean {
  if (!vm) return false
  const s = String(vm.status || '').toLowerCase()
  if (s === 'stopped' || s === 'dead' || s === 'disabled') return false
  return Boolean(
    vm.active || s === 'running' || s === 'ok' || (!s && vm.has_token)
  )
}

/** Distinguish individual Pro plans as in the Codex CLI; preserve unknown ids. */
export function openaiPlanLabel(planType: unknown): string {
  const raw = String(planType || '').trim()
  switch (raw.toLowerCase()) {
    case '':
      return 'GPT'
    case 'free':
    case 'free_workspace':
    case 'guest':
      return 'Free'
    case 'go':
      return 'Go'
    case 'plus':
      return 'Plus'
    case 'prolite':
      return 'Pro 100'
    case 'pro':
      return 'Pro 200'
    case 'promax':
      return 'Pro 500'
    case 'self_serve_business_prolite':
      return 'Business Premium'
    case 'team':
    case 'self_serve_business_usage_based':
      return 'Business'
    case 'business':
    case 'ent26':
    case 'enterprise_cbp_automation':
    case 'enterprise_cbp_usage_based':
    case 'enterprise':
    case 'hc':
      return 'Enterprise'
    case 'edu':
    case 'education':
      return 'Edu'
    case 'edu_plus':
      return 'Edu Plus'
    case 'edu_pro':
      return 'Edu Pro'
    default:
      return raw
  }
}

export type TeamSeat = 'premium' | 'standard'

/** Team seat from the verified `seat_tier` (e.g. `team_premium`); null when absent or unrecognised. */
export function teamSeat(seatTier: string | null | undefined): TeamSeat | null {
  if (seatTier === 'team_tier_1') return 'premium'
  const seat = seatTier?.match(/^team_(?:[a-z0-9]+_)*(premium|standard)$/)?.[1]
  return seat === 'premium' || seat === 'standard' ? seat : null
}

export function claudeTier(vm: Vm | undefined): StatusTone {
  if (isPlanHidden(vm)) {
    const text = isCodexVm(vm) ? 'GPT' : vm?.gemini ? 'Gemini' : 'Claude'
    return { key: 'hidden', label: text, cls: 'none', text }
  }
  if (isCodexVm(vm)) {
    if (!vm?.has_token)
      return { key: 'none', label: '—', cls: 'none', text: '—' }
    const plan = openaiPlanLabel(vm?.plan_type || vm?.chatgpt_plan_type)
    return { key: 'codex', label: plan, cls: 'codex', text: plan }
  }
  if (!vm?.has_token) return { key: 'none', label: '—', cls: 'none', text: '—' }
  // Legacy account_tier may come from Fable usage or a default Pro policy.
  const verified = vm.verified_subscription
  const rateLimitTier = verified ? verified.rate_limit_tier : vm.rate_limit_tier
  let raw = String(verified?.subscription_type || vm.subscription_type || '')
    .trim()
    .toLowerCase()
  const profileTier = String(vm.account_tier || '')
    .trim()
    .toLowerCase()
  if (
    !verified &&
    vm.account_tier_source === 'profile' &&
    (profileTier === 'pro' || profileTier === 'max')
  ) {
    raw = profileTier
  } else if (
    !verified &&
    (!raw || raw === 'free' || raw === 'pro') &&
    /(?:^|_)claude_max(?:_|$)/i.test(String(rateLimitTier || ''))
  ) {
    // Imported credentials may carry a default Pro subscription.
    raw = 'max'
  }
  const labels: Record<string, string> = {
    free: 'Free',
    pro: 'Pro',
    max: 'Max',
    team: 'Team',
    enterprise: 'Enterprise',
  }
  let label = Object.prototype.hasOwnProperty.call(labels, raw)
    ? labels[raw]
    : ''
  if (!label)
    return { key: 'unknown', label: '未识别', cls: 'none', text: '未识别' }
  if (raw === 'team') {
    const seat = teamSeat(verified?.seat_tier)
    if (seat === 'premium') label = 'Team Premium'
    if (seat === 'standard') label = 'Team Standard'
  }
  if (raw === 'max') {
    const multiplier = String(rateLimitTier || '').match(
      /(?:^|_)claude_max_(5x|20x)(?:_|$)/i
    )?.[1]
    if (multiplier) label += ` ${multiplier.toLowerCase()}`
  }
  return {
    key: raw,
    label,
    cls: raw === 'max' || raw === 'pro' ? raw : 'none',
    text: label,
  }
}

export function vmBuckets(vms: Vm[]) {
  const b = { available: 0, unavailable: 0, restricted: 0 }
  for (const vm of vms) {
    if (availabilityStateOf(vm) === 'available') {
      b.available += 1
      if (isRestrictedSchedule(vm)) b.restricted += 1
    } else {
      b.unavailable += 1
    }
  }
  return b
}

export type FleetGroup = PoolAvailabilityState

/** 顶层二态分桶（可用 / 不可用）：受限槽位保留在 `available` 内并自动沉底。 */
export function fleetGroup(vm: Vm): FleetGroup {
  return availabilityStateOf(vm)
}

export function fleetCounts(vms: Vm[]): Record<FleetGroup | 'all', number> {
  const c: Record<FleetGroup | 'all', number> = {
    all: vms.length,
    available: 0,
    unavailable: 0,
  }
  for (const vm of vms) c[fleetGroup(vm)] += 1
  return c
}

export type MainPoolSummary = {
  total: number
  available: number
  unrestricted: number
  restricted: number
  unavailable: number
}

export function mainPoolCounts(
  vms: Vm[]
): Record<MainPoolKind, MainPoolSummary> {
  const out: Record<MainPoolKind, MainPoolSummary> = {
    anthropic: {
      total: 0,
      available: 0,
      unrestricted: 0,
      restricted: 0,
      unavailable: 0,
    },
    openai: {
      total: 0,
      available: 0,
      unrestricted: 0,
      restricted: 0,
      unavailable: 0,
    },
    google: {
      total: 0,
      available: 0,
      unrestricted: 0,
      restricted: 0,
      unavailable: 0,
    },
  }
  for (const vm of vms) {
    const bucket = out[mainPoolOf(vm)]
    bucket.total += 1
    if (availabilityStateOf(vm) === 'available') {
      bucket.available += 1
      if (isRestrictedSchedule(vm)) bucket.restricted += 1
      else bucket.unrestricted += 1
    } else {
      bucket.unavailable += 1
    }
  }
  return out
}

/**
 * 这台槽的凭证是不是已经废了（吊销 / 过期 / 后端判定不可调度）。
 */
export function vmCredDead(vm: Vm): boolean {
  if (vm.gemini) return vm.gemini.account_health?.status === 'reauth_required'
  if (parkedGrantDeath(vm) || vmRevoked(vm)) return true
  if (unschedulableTone(vm) != null) return true
  if (
    vm.unavailable_reasons?.some(
      (r) =>
        r === 'permanent_ban' ||
        r === 'auth_dead' ||
        r === 'license_invalid' ||
        r === 'hard_fault_cooldown'
    )
  ) {
    return true
  }
  const k = poolStatus(vm).key
  return k === 'bad' || k === 'revoke' || k === 'unschedulable'
}

/** 运维手动关闭调度（非死票）：用于在「不可用」区中适当降亮区分。 */
export function vmManuallyOff(vm: Vm): boolean {
  if (availabilityStateOf(vm) !== 'unavailable' || vmCredDead(vm)) return false
  if (vm.gemini) {
    return vm.gemini.operator_disabled === true
  }
  return (
    vm.schedule_state === 'off' ||
    vm.schedulable === false ||
    poolStatus(vm).key === 'off'
  )
}

/**
 * 这台槽「失效」发生的时间点，越大越近。用于把最近坏掉的排在无效组最前面
 * —— 运维要先看刚出事的那台，而不是按 vm-01/vm-02 的命名顺序翻。
 *
 * 取所有已知失效时间戳的最大值：探测失败时间与刷票时间各自独立更新，
 * 谁更新谁代表这台槽最后一次「有动静」。都没有则回 0，排到本组最后。
 */
export function vmFailedAt(vm: Vm): number {
  // 已记录失效时刻（吊销/不可调度）就用它；否则 last_probe 每次探测都会刷新，
  // 死号会一直显示「刚刚」。
  const recorded = Date.parse(String(vm.unschedulable_at || ''))
  if (Number.isFinite(recorded)) return recorded
  const stamps: unknown[] = [
    vm.last_probe?.at,
    vm.refreshed_at,
    vm.worker_credential?.expires_at,
    vm.expires_at,
  ]
  let max = 0
  for (const raw of stamps) {
    if (raw == null) continue
    const ms = typeof raw === 'number' ? raw : Date.parse(String(raw))
    if (Number.isFinite(ms) && ms > max) max = ms
  }
  return max
}

export function healthScore(vms: Vm[]): number {
  if (!vms.length) return 0
  const b = vmBuckets(vms)
  const unrestricted = Math.max(0, b.available - b.restricted)
  return Math.round((unrestricted * 100 + b.restricted * 75) / vms.length)
}

export function normalizeVmFilter(f: string): 'all' | PoolAvailabilityState {
  if (
    f === 'available' ||
    f === 'ok' ||
    f === 'pool' ||
    f === 'restricted' ||
    f === 'caution' ||
    f === 'cool' ||
    f === 'warn' ||
    f === 'quota' ||
    f === 'quota_exhausted' ||
    f === 'host_verified' ||
    f === 'pending' ||
    f === 'host_failed'
  ) {
    return 'available'
  }
  if (
    f === 'unavailable' ||
    f === 'off' ||
    f === 'none' ||
    f === 'bad' ||
    f === 'revoke' ||
    f === 'unschedulable' ||
    f === 'dead'
  ) {
    return 'unavailable'
  }
  return 'all'
}

type ProxyRef = {
  host?: string
  port?: number | string
  id?: string
  scheme?: string
  kind?: string
  label?: string | null
  node_id?: string | null
  node_name?: string | null
}

export type LocalProxyLabelOpts = {
  /** Cluster node display name. Empty + reveal = control plane. */
  nodeName?: string | null
  /** Fallback when the node record is gone but we still know the id. */
  nodeId?: string | null
  /** Admin/super may see node names; tenants get the generic label. */
  revealNode?: boolean
}

function isLocalProxyLabelOpts(value: unknown): value is LocalProxyLabelOpts {
  return (
    !!value &&
    typeof value === 'object' &&
    ('nodeName' in value || 'nodeId' in value || 'revealNode' in value)
  )
}

/**
 * Shared local-proxy display label.
 * Tenant: `local代理`. Control plane (admin): `当前VPS local代理`.
 * Extension node (admin): `${nodeName}local代理`.
 */
export function localProxyText(
  opts?: LocalProxyLabelOpts | string | null
): string {
  if (!isLocalProxyLabelOpts(opts) || !opts.revealNode) return 'local代理'
  const name =
    String(opts.nodeName || '').trim() || String(opts.nodeId || '').trim()
  return name ? `${name}local代理` : '当前VPS local代理'
}

/**
 * 槽位所在节点的显示名。`revealNode` 为假（页面能力不允许看节点）时一律返回通用的
 * `local`，不读后端可能残留的 `node_name` / `node_id`。
 */
export function slotNodeLabel(
  vm: Pick<Vm, 'node_name' | 'node_id'> | null | undefined,
  revealNode: boolean
): string {
  if (!revealNode) return 'local'
  return vm?.node_name || vm?.node_id || 'local'
}

/** Prefer the API's `node_name` field (present only for admin). */
export function localProxyOptsFromProxy(
  proxy?: ProxyRef | null,
  fallback?: LocalProxyLabelOpts
): LocalProxyLabelOpts {
  // 调用方明确不允许看节点时，不因代理上残留的 node_name 改成显示节点。
  if (
    fallback?.revealNode !== false &&
    proxy &&
    Object.prototype.hasOwnProperty.call(proxy, 'node_name')
  ) {
    return {
      nodeName: proxy.node_name ?? null,
      nodeId: proxy.node_id ?? null,
      revealNode: true,
    }
  }
  return fallback ?? { revealNode: false }
}

function isLocalProxyRef(proxy: ProxyRef): boolean {
  return (
    String(proxy.id || '').startsWith('px-local') ||
    proxy.scheme === 'local' ||
    proxy.kind === 'local' ||
    proxy.host === 'local'
  )
}

/** Local labels come from placement, not the control-plane probe IP. */
export function proxyHostLabel(
  proxy: ProxyRef | undefined,
  opts?: LocalProxyLabelOpts | string | null
): string {
  if (!proxy) return '—'
  if (isLocalProxyRef(proxy)) {
    return localProxyText(
      localProxyOptsFromProxy(
        proxy,
        isLocalProxyLabelOpts(opts) ? opts : undefined
      )
    )
  }
  if (proxy.host) {
    const host =
      proxy.host.includes(':') && !proxy.host.startsWith('[')
        ? `[${proxy.host}]`
        : proxy.host
    return `${host}${proxy.port != null ? `:${proxy.port}` : ''}`
  }
  return proxy.id || '—'
}

/** 带代理名称的地址：`名称 · host:port`；没起名就退回 proxyHostLabel()。 */
export function proxyNamedLabel(
  proxy: ProxyRef | undefined,
  opts?: LocalProxyLabelOpts | string | null
): string {
  const host = proxyHostLabel(proxy, opts)
  const name = proxy?.label?.trim()
  return name && host !== '—' ? `${name} · ${host}` : host
}
