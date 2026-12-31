import type { StatusTone } from '@/types/status'
import { fmtCountdown, pct } from '@/lib/format'
import { fablePlanDenied, requestLimit, windowLimited } from '@/lib/vm-status'

export type FableSubject = Record<string, unknown>

function num(v: unknown): number {
  const n = Number(v)
  return Number.isFinite(n) ? n : 0
}

function relMs(ms: number): string {
  const s = Math.round(Math.abs(ms) / 1000)
  if (s < 60) return `${s}s`
  if (s < 3600) return `${Math.round(s / 60)}m`
  if (s < 86400) return `${Math.round(s / 3600)}h`
  return `${Math.round(s / 86400)}d`
}

export function expiresAtToMs(v: unknown): number {
  if (v == null || v === '') return 0
  if (typeof v === 'number' && Number.isFinite(v)) {
    return v < 10_000_000_000 ? v * 1000 : v
  }
  const str = String(v).trim()
  if (!str) return 0
  if (/^\d+(\.\d+)?$/.test(str)) {
    const n = Number(str)
    if (!Number.isFinite(n) || n <= 0) return 0
    return n < 10_000_000_000 ? n * 1000 : n
  }
  const parsed = Date.parse(str)
  return Number.isFinite(parsed) ? parsed : 0
}

export function resetCountdown(v: unknown, now = Date.now()): string | null {
  const t = expiresAtToMs(v)
  if (!t) return null
  const left = t - now
  if (left <= 0) return '已过重置'
  return fmtCountdown(left)
}

export function fmtResetClock(v: unknown): string | null {
  const t = expiresAtToMs(v)
  if (!t) return null
  const d = new Date(t)
  if (!Number.isFinite(d.getTime())) return null
  const pad = (n: number) => String(n).padStart(2, '0')
  return `${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}:${pad(d.getSeconds())}`
}

export function fmtReset(v: unknown): string {
  if (!v) return ''
  const t = expiresAtToMs(v)
  if (!t) return String(v)
  const d = t - Date.now()
  return d >= 0 ? `${relMs(d)} 后重置` : '已过重置'
}

export function statusColorForPct(p: number): string {
  if (p >= 100) return 'var(--status-bad)'
  if (p >= 95) return 'var(--status-warn)'
  if (p >= 85) return 'var(--status-caution)'
  return 'var(--status-ok)'
}

export function inventedFableWindow(subject: FableSubject): boolean {
  const fb = (subject.fable as Record<string, unknown> | undefined) || {}
  const st = num(fb.status)
  if (fb.ok) return false
  if (st !== 429 && !fb.limited) return false
  const oi = subject.utilization_7d_oi
  const reset = subject.reset_7d_oi
  if (oi == null && !reset) return true
  const n = Number(oi)
  const norm = Number.isFinite(n) ? (n > 1.5 ? n / 100 : n) : null
  return norm != null && norm >= 1 && !reset
}

export const FABLE_NO_CREDITS_TEXT = '无额度'

export const FABLE_PLAN_TEXT = '仅 Max 或 Team Premium'

function fablePlanRestricted(subject: FableSubject): boolean {
  return subject.fable_requires_max === true
}

export function fableCreditsRequired(
  subject: FableSubject,
  now = Date.now()
): boolean {
  const mark = subject.fable_credits_required as
    Record<string, unknown> | null | undefined
  if (!mark) return false
  const until = expiresAtToMs(mark.until)
  return until > now
}

export function fableUsedOf(subject: FableSubject): number | null {
  const fb = (subject.fable as Record<string, unknown> | undefined) || {}
  if (fablePlanDenied(fb) || inventedFableWindow(subject)) {
    return null
  }
  const raw = subject.utilization_7d_oi ?? fb.utilization
  if (typeof raw !== 'number' && typeof raw !== 'string') return null
  if (typeof raw === 'string' && !raw.trim()) return null
  const used = Number(raw)
  return Number.isFinite(used) && used >= 0 ? used : null
}

export function fableWeeklyFull(subject: FableSubject): boolean {
  const fb = (subject.fable as Record<string, unknown> | undefined) || {}
  const used = fableUsedOf(subject)
  if (windowLimited(subject.status_7d_oi, pct(used))) return true
  if (used != null) return pct(used) >= 100
  return Boolean(fb.limited)
}

export function fableProbeLabel(subject: FableSubject): string {
  const fb = subject.fable as Record<string, unknown> | undefined
  if (fablePlanRestricted(subject)) return FABLE_PLAN_TEXT
  if (fablePlanDenied(fb)) return '无 Fable 权限'
  if (fableCreditsRequired(subject)) return FABLE_NO_CREDITS_TEXT
  if (!fb) return '未探测'
  if (fb.banned) return '账号拒'
  if (fableWeeklyFull(subject)) return '周额度满'
  if (fb.ok) return '可用'
  const err = String(fb.error || '')
  if (/invalid_grant|refresh token|oauth refresh/i.test(err)) return '未探测'
  return String(fb.error || '—')
}

export function fableState(subject: FableSubject): {
  usedPct: number | null
  tone: StatusTone
} {
  const fb = subject.fable as Record<string, unknown> | undefined
  if (fb?.banned)
    return { usedPct: null, tone: { key: 'bad', cls: 'bad', text: '拒' } }
  if (fablePlanRestricted(subject)) {
    return {
      usedPct: null,
      tone: { key: 'none', cls: 'none', text: FABLE_PLAN_TEXT },
    }
  }
  if (fableCreditsRequired(subject)) {
    return {
      usedPct: null,
      tone: { key: 'bad', cls: 'bad', text: FABLE_NO_CREDITS_TEXT },
    }
  }
  if (fablePlanDenied(fb)) {
    return {
      usedPct: null,
      tone: { key: 'bad', cls: 'bad', text: '无 Fable 权限' },
    }
  }
  const used = fableUsedOf(subject)
  if (used != null) {
    const u = pct(used)
    return {
      usedPct: u,
      tone: { key: 'ok', cls: 'ok', text: `${u.toFixed(1)}%` },
    }
  }
  if (!fb)
    return { usedPct: null, tone: { key: 'none', cls: 'none', text: '未探测' } }
  if (fableWeeklyFull(subject)) {
    return { usedPct: null, tone: { key: 'warn', cls: 'warn', text: '满' } }
  }
  if (fb.ok)
    return { usedPct: null, tone: { key: 'ok', cls: 'ok', text: '可用' } }
  return { usedPct: null, tone: { key: 'none', cls: 'none', text: '—' } }
}

export type SessionCapacity = {
  active: number
  max: number
}

export type ConcurrencyInfo = {
  max: number
  inf: number
  cooling: boolean
  title: string
}

export type RpmInfo = {
  max: number
  n: number
  hot: boolean
}

export type VmCostSummary = {
  w: number
  today: number
  total: number
  req: number
  tok: number
}

export type WeeklySplitSummary = {
  share: number
  regularUsed: number
  regularRemain: number
  regularFill: number
  fableUsed: number
  fableRemain: number
  fableFill: number
}

export function sessionCapOf(subject: FableSubject): SessionCapacity | null {
  const sessions = subject.sessions as
    { active?: number; max?: number } | undefined
  const max = Number(subject.session_max ?? sessions?.max ?? 0)
  if (!max) return null
  const active = Number(subject.session_active ?? sessions?.active ?? 0)
  return { active, max }
}

export function concInfo(
  subject: FableSubject,
  tiers?: Record<string, { max_concurrency?: number }>
): ConcurrencyInfo {
  const max =
    requestLimit(subject) ||
    defaultConc(tiers, String(subject.account_tier || ''))
  const inf = num(subject.inflight)
  const coolUntil = num(subject.fable_cooldown_until)
  const cooling = Boolean(coolUntil) && coolUntil > Date.now()
  const sess = sessionCapOf(subject)
  const title = cooling
    ? `Fable 冷却${subject.fable_cooldown_reason ? ' · ' + String(subject.fable_cooldown_reason) : ''}`
    : `账号 ${inf}/${max}${sess ? ` · 会话 ${sess.active}/${sess.max}` : ''}`
  return { max, inf, cooling, title }
}

export function rpmInfo(
  subject: FableSubject,
  acc?: FableSubject
): RpmInfo | null {
  const max = Number(acc?.max_rpm ?? subject.max_rpm ?? 0)
  const n = Number(acc?.rpm ?? subject.rpm ?? 0)
  if (!max) return null
  return { max, n, hot: n >= max }
}

export function defaultConc(
  tiers: Record<string, { max_concurrency?: number }> | undefined,
  tier?: string
): number {
  const key = tier === 'pro' || tier === 'max' ? tier : 'default'
  const n = Number(
    tiers?.[key]?.max_concurrency ?? tiers?.default?.max_concurrency
  )
  return Number.isFinite(n) && n >= 0 ? n : 2
}

export function vmCost(subject: FableSubject): VmCostSummary {
  return {
    w: num(subject.window_5h_cost),
    today: num(subject.today_cost),
    total: num(subject.total_cost),
    req: num(subject.window_5h_requests) || num(subject.today_requests),
    tok: num(subject.window_5h_tokens) || num(subject.today_tokens),
  }
}

export function extraUsageText(ex: unknown): string {
  if (!ex || typeof ex !== 'object') return '—'
  const e = ex as Record<string, unknown>
  const on = e.is_enabled ? '开' : '关'
  const u = e.utilization != null ? `${pct(e.utilization).toFixed(0)}%` : '—'
  return `${on} · ${u}${e.status ? ' · ' + String(e.status) : ''}`
}

export function fableCardInfo(subject: FableSubject): {
  usedPct: number | null
  reset: string
  bits: string[]
  badgeText: string
  badgeCls: 'ok' | 'warn' | 'bad' | 'none'
} {
  const fb = subject.fable as Record<string, unknown> | undefined
  const used = fableUsedOf(subject)
  const reset = String(subject.reset_7d_oi || fb?.reset || '')
  const bits: string[] = []
  const coolUntil = num(subject.fable_cooldown_until)
  if (coolUntil && coolUntil > Date.now()) bits.push('冷却中')
  if (fb?.banned) bits.unshift('账号拒')
  else if (fableWeeklyFull(subject)) bits.unshift('周额度满')
  if (reset) bits.push(fmtReset(reset))
  const planRestricted = fablePlanRestricted(subject)
  const noCredits = fableCreditsRequired(subject)
  if (planRestricted) bits.unshift('Fable 只派给 Max 或 Team Premium 账号')
  else if (noCredits) bits.unshift('需 usage credits，已暂停 Fable 调度')

  if (used != null && !noCredits && !planRestricted) {
    return { usedPct: pct(used), reset, bits, badgeText: '', badgeCls: 'ok' }
  }
  const txt = fableProbeLabel(subject)
  let badgeCls: 'ok' | 'warn' | 'bad' | 'none' = 'none'
  if (planRestricted) {
    badgeCls = 'none'
  } else if (noCredits) {
    badgeCls = 'bad'
  } else if (fb) {
    if (fablePlanDenied(fb) || fb.banned) {
      badgeCls = 'bad'
    } else if (fb.limited) {
      badgeCls = 'warn'
    } else if (fb.ok) {
      badgeCls = 'ok'
    }
  }
  const fullBits = [String(fb?.model || 'claude-fable-5'), ...bits]
  return { usedPct: null, reset, bits: fullBits, badgeText: txt, badgeCls }
}

export function weeklySplitInfo(
  subject: FableSubject
): WeeklySplitSummary | null {
  const s = subject.weekly_split as Record<string, unknown> | undefined
  if (!s?.enabled) return null
  const rawShare = s.fable_share
  const share =
    typeof rawShare === 'number' && rawShare >= 0 && rawShare <= 1
      ? rawShare
      : 0.5
  const regularShare = 1 - share
  const regularUsed = num(s.regular_used_weekly)
  const regularRemain = num(s.regular_remain_weekly)
  const fableUsed = num(s.fable_used_weekly)
  const fableRemain = num(s.fable_remain_weekly)
  return {
    share,
    regularUsed,
    regularRemain,
    regularFill:
      regularShare > 0 ? Math.min(100, (regularUsed / regularShare) * 100) : 0,
    fableUsed,
    fableRemain,
    fableFill: share > 0 ? Math.min(100, (fableUsed / share) * 100) : 0,
  }
}
