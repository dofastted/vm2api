import type { Vm } from '@/types/panel-vm'
import { expiresAtToMs } from '@/lib/fable-status'
import { isCodexVm } from '@/lib/vm-kind'
import { openaiPlanLabel, vmCredDead } from '@/lib/vm-status'

export type SubscriptionExpirySource = 'manual' | 'oauth'
export type SubscriptionExpiryTone = 'muted' | 'caution' | 'warn' | 'bad'

export type SubscriptionExpiryReadout = {
  ms: number
  raw: string
  source: SubscriptionExpirySource
  dateText: string
  shortDate: string
  badgeText: string
  detailText: string
  title: string
  tone: SubscriptionExpiryTone
  daysLeft: number | null
  staleOauthCycle: boolean
}

const DAY_MS = 86_400_000
const WARN_DAYS = 7
const NEAR_DAYS = 3
const CALENDAR_DATE_RE = /^(\d{4})-(\d{2})-(\d{2})$/
const FREE_OPENAI_PLANS = new Set(['free', 'free_workspace', 'guest'])

function pad2(n: number): string {
  return String(n).padStart(2, '0')
}

export function formatLocalCalendarDate(date: Date): string {
  return `${date.getFullYear()}-${pad2(date.getMonth() + 1)}-${pad2(date.getDate())}`
}

export function shiftCalendarDate(baseDate: string, days: number): string {
  const match = CALENDAR_DATE_RE.exec(baseDate.trim())
  const base = match
    ? new Date(Number(match[1]), Number(match[2]) - 1, Number(match[3]))
    : new Date()
  const shifted = new Date(
    base.getFullYear(),
    base.getMonth(),
    base.getDate() + days
  )
  return formatLocalCalendarDate(shifted)
}

function parseSubscriptionExpiryMs(
  raw: string
): { ms: number; dateText: string; year: number; monthDay: string } | null {
  const trimmed = raw.trim()
  if (!trimmed) return null
  const dateMatch = CALENDAR_DATE_RE.exec(trimmed)
  if (dateMatch) {
    const y = Number(dateMatch[1])
    const m = Number(dateMatch[2])
    const d = Number(dateMatch[3])
    const localEnd = new Date(y, m - 1, d, 23, 59, 59, 999)
    if (
      !Number.isFinite(localEnd.getTime()) ||
      localEnd.getFullYear() !== y ||
      localEnd.getMonth() !== m - 1 ||
      localEnd.getDate() !== d
    ) {
      return null
    }
    return {
      ms: localEnd.getTime(),
      dateText: trimmed,
      year: y,
      monthDay: `${pad2(m)}-${pad2(d)}`,
    }
  }
  const ms = expiresAtToMs(trimmed)
  if (!ms) return null
  const date = new Date(ms)
  if (!Number.isFinite(date.getTime())) return null
  return {
    ms,
    dateText: formatLocalCalendarDate(date),
    year: date.getFullYear(),
    monthDay: `${pad2(date.getMonth() + 1)}-${pad2(date.getDate())}`,
  }
}

function rawSubscriptionExpiryOf(
  vm: Vm
): { raw: string; source: SubscriptionExpirySource } | null {
  const unified = String(vm.subscription_expires_at || '').trim()
  if (unified) {
    const source: SubscriptionExpirySource =
      vm.subscription_expires_source === 'manual'
        ? 'manual'
        : vm.subscription_expires_source === 'oauth' ||
            (isCodexVm(vm) && !vm.gemini)
          ? 'oauth'
          : 'manual'
    return { raw: unified, source }
  }
  if (isCodexVm(vm) && !vm.gemini) {
    const legacy = String(vm.chatgpt_subscription_active_until || '').trim()
    if (legacy) return { raw: legacy, source: 'oauth' }
  }
  return null
}

function hasLivePaidOpenaiPlan(vm: Vm): boolean {
  if (
    !isCodexVm(vm) ||
    vm.plan_hidden === true ||
    vm.gemini ||
    vm.has_token === false ||
    Boolean(vm.refresh_error) ||
    vmCredDead(vm)
  ) {
    return false
  }
  const plan = String(vm.plan_type || '')
    .trim()
    .toLowerCase()
  return Boolean(plan) && !FREE_OPENAI_PLANS.has(plan)
}

/**
 * Resolve unified subscription expiry metadata for list badges, rack cards,
 * sorting, and detail views. Returns `null` when no subscription expiry is known.
 */
export function resolveSubscriptionExpiry(
  vm: Vm,
  now = Date.now()
): SubscriptionExpiryReadout | null {
  const entry = rawSubscriptionExpiryOf(vm)
  if (!entry) return null
  const parsed = parseSubscriptionExpiryMs(entry.raw)
  if (!parsed) return null

  const { ms, dateText, year, monthDay } = parsed
  const nowYear = new Date(now).getFullYear()
  const shortDate =
    year === nowYear ? monthDay : `${String(year).slice(-2)}-${monthDay}`
  const sourceLabel =
    entry.source === 'manual' ? '手工登记' : '源自 OAuth id_token'

  if (ms <= now) {
    if (entry.source === 'oauth' && hasLivePaidOpenaiPlan(vm)) {
      const livePlan = openaiPlanLabel(vm.plan_type)
      return {
        ms,
        raw: entry.raw,
        source: entry.source,
        dateText,
        shortDate,
        badgeText: `${shortDate} · 待刷新`,
        detailText: `${dateText}（凭证周期已过，实时套餐仍有效）`,
        title: `${sourceLabel}（${dateText}）。实时 /wham/usage 仍为 ${livePlan} 付费套餐，可能已自动续费；重新登录或手工设置可更新到期日`,
        tone: 'caution',
        daysLeft: 0,
        staleOauthCycle: true,
      }
    }
    return {
      ms,
      raw: entry.raw,
      source: entry.source,
      dateText,
      shortDate,
      badgeText: `${shortDate} · 已到期`,
      detailText: `${dateText} · 已到期`,
      title:
        entry.source === 'manual'
          ? `${sourceLabel}订阅到期：${dateText}（已到期）`
          : `${sourceLabel}：${dateText}（已到期，非 Access Token 或额度重置时间）`,
      tone: 'bad',
      daysLeft: 0,
      staleOauthCycle: false,
    }
  }

  const daysLeft = Math.max(1, Math.ceil((ms - now) / DAY_MS))
  const tone: SubscriptionExpiryTone =
    daysLeft <= NEAR_DAYS ? 'bad' : daysLeft <= WARN_DAYS ? 'warn' : 'muted'

  return {
    ms,
    raw: entry.raw,
    source: entry.source,
    dateText,
    shortDate,
    badgeText: `${shortDate} · ${daysLeft}d`,
    detailText: `${dateText}（剩 ${daysLeft} 天）`,
    title:
      entry.source === 'manual'
        ? `${sourceLabel}订阅到期：${dateText}（剩余 ${daysLeft} 天）`
        : `${sourceLabel}：${dateText}（剩余 ${daysLeft} 天，非 Access Token 或额度重置时间）`,
    tone,
    daysLeft,
    staleOauthCycle: false,
  }
}

export function subscriptionSortKey(vm: Vm, now = Date.now()): number | null {
  return resolveSubscriptionExpiry(vm, now)?.ms ?? null
}

export function subscriptionDateInputValue(vm: Vm | null | undefined): string {
  if (!vm) return ''
  const entry = rawSubscriptionExpiryOf(vm)
  if (!entry) return ''
  return parseSubscriptionExpiryMs(entry.raw)?.dateText ?? ''
}
