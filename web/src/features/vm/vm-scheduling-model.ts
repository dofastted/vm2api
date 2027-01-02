import type { Vm, VmQuotaOverride, VmQuotaView } from '@/types/panel-vm'
import type { VmPatch } from '@/lib/api'
import { isCodexVm } from '@/lib/vm-kind'
import { DAILY_SESSION_LIMIT_MAX } from '@/features/settings/quota-values'
import capacityDefaults from '../../../../config/capacity-defaults.json'

export type Knob<T> = { own: boolean; value: T }
export type QuotaKey = keyof VmQuotaView
export type QuotaFieldKind = 'ratio' | 'bool' | 'int'
export type DayPreset = 'all' | 'weekday' | 'weekend' | 'custom'

export const DEFAULT_SLOT_WEIGHT = 10
export const SLOT_WEIGHT_MIN = 1
export const SLOT_WEIGHT_MAX = 100
export const WEIGHT_STEPS: readonly [number, string][] = [
  [1, '1'],
  [5, '5'],
  [10, '10 (默认)'],
  [20, '20'],
  [50, '50'],
  [100, '100'],
]

export type Draft = {
  seats: Knob<number>
  primary: Knob<number>
  subagents: Knob<number>
  conc: Knob<number>
  rpm: Knob<number>
  sessions: Knob<number>
  warm: Knob<number>
  level: 'auto' | number
  weight: Knob<number>
  quota: Record<QuotaKey, Knob<number | boolean>>
  hours: {
    own: boolean
    start: string
    end: string
    days: number[]
    timezone?: string
  }
}

export const ALL_DAYS = [0, 1, 2, 3, 4, 5, 6]
export const HHMM = /^([01]\d|2[0-3]):[0-5]\d$/
export const DAY_LABELS = ['日', '一', '二', '三', '四', '五', '六']

export const QUOTA_FIELDS: {
  key: QuotaKey
  kind: QuotaFieldKind
  label: string
  desc: string
}[] = [
  {
    key: 'limit_5h',
    kind: 'ratio',
    label: '5h 闸线',
    desc: '5h 用量到这里写成受限并切号',
  },
  {
    key: 'limit_7d',
    kind: 'ratio',
    label: '7d 闸线',
    desc: '7d 用量到这里写成受限并切号',
  },
  {
    key: 'block_on_5h',
    kind: 'bool',
    label: '5h 闸生效',
    desc: '关掉后不按 5h 拦截',
  },
  {
    key: 'block_on_7d',
    kind: 'bool',
    label: '7d 闸生效',
    desc: '关掉后不按 7d 拦截',
  },
  {
    key: 'weekly_split',
    kind: 'bool',
    label: '周仓拆分',
    desc: '7d 一半留给 Fable（实验）',
  },
  {
    key: 'daily_session_limit',
    kind: 'int',
    label: '每日新会话上限',
    desc: '单槽每日允许新建的主会话数；0 = 本槽不限（覆盖全局分档）。',
  },
  {
    key: 'daily_image_limit',
    kind: 'int',
    label: '每日生图上限',
    desc: '单账号每日最多生成的图片张数；达上限后仅跳过生图请求，不影响正常文本对话。0 = 本槽不限。',
  },
]

const QUOTA_FIELD_KIND: Record<QuotaKey, QuotaFieldKind> = Object.fromEntries(
  QUOTA_FIELDS.map(({ key, kind }) => [key, kind])
) as Record<QuotaKey, QuotaFieldKind>

export const LEVELS = Array.from({ length: 10 }, (_, i) => i + 1)

export const DAY_PRESET_DAYS: Record<Exclude<DayPreset, 'custom'>, number[]> = {
  all: ALL_DAYS,
  weekday: [1, 2, 3, 4, 5],
  weekend: [0, 6],
}

export function fmtQuota(key: QuotaKey, value: unknown): string {
  const kind = QUOTA_FIELD_KIND[key]
  if (kind === 'ratio') return `${Math.round(Number(value) * 100)}%`
  if (kind === 'int') {
    const n = Math.max(0, Math.round(Number(value) || 0))
    if (n <= 0) return '不限'
    return key === 'daily_image_limit' ? `${n} 张/天` : `${n} 个/天`
  }
  return value ? '开' : '关'
}

export function quotaBaseOf(vm: Vm): Partial<VmQuotaView> | null | undefined {
  return isCodexVm(vm) ? vm.openai_quota_inherited : vm.quota_inherited
}

export function quotaFieldsOf(vm: Vm) {
  return isCodexVm(vm)
    ? QUOTA_FIELDS.filter(
        ({ key }) =>
          key === 'limit_5h' ||
          key === 'limit_7d' ||
          key === 'daily_image_limit'
      )
    : QUOTA_FIELDS.filter(({ key }) => key !== 'daily_image_limit')
}

export function draftOf(vm: Vm): Draft {
  const inherited = vm.scheduling_inherited
  const override = vm.quota_override || {}
  const quotaBase = quotaBaseOf(vm)
  const quota = Object.fromEntries(
    QUOTA_FIELDS.map(({ key, kind }) => {
      const own = override[key] != null
      const raw = own ? override[key] : quotaBase?.[key]
      const value =
        kind === 'ratio'
          ? Math.round(Number(raw ?? 0.85) * 100)
          : kind === 'int'
            ? Math.min(
                DAILY_SESSION_LIMIT_MAX,
                Math.max(0, Math.round(Number(raw ?? 0) || 0))
              )
            : Boolean(raw)
      return [key, { own, value }]
    })
  ) as Draft['quota']
  return {
    warm: {
      own: vm.ws_warm_target_override === true,
      value: vm.ws_warm_target ?? inherited?.ws_warm_target ?? NaN,
    },
    seats: {
      own: vm.session_slots_override === true,
      value: Number(
        vm.session_slots ??
          inherited?.session_slots ??
          capacityDefaults.anthropic_pro.session_slots
      ),
    },
    primary: {
      own: vm.max_primary_sessions_override === true,
      value: Number(
        vm.max_primary_sessions ??
          inherited?.max_primary_sessions ??
          vm.session_slots ??
          capacityDefaults.anthropic_pro.session_slots
      ),
    },
    subagents: {
      own: vm.max_subagents_per_session_override === true,
      value: Number(
        vm.max_subagents_per_session ??
          inherited?.max_subagents_per_session ??
          (isCodexVm(vm)
            ? 0
            : capacityDefaults.anthropic_pro.max_subagents_per_session)
      ),
    },
    conc: {
      own: vm.concurrency_override === true,
      value: Number(
        vm.max_concurrency ??
          inherited?.max_concurrency ??
          (isCodexVm(vm)
            ? capacityDefaults.openai_plus
            : capacityDefaults.anthropic_pro
          ).max_concurrency
      ),
    },
    rpm: {
      own: vm.rpm_override === true,
      value: Number(vm.max_rpm ?? inherited?.max_rpm ?? 0),
    },
    sessions: {
      own: vm.max_sessions_override === true,
      value: Number(vm.max_sessions ?? inherited?.max_sessions ?? 0),
    },
    level: (() => {
      const savedManual = Number(vm.schedule_level_manual)
      if (
        Number.isInteger(savedManual) &&
        savedManual >= 1 &&
        savedManual <= 10
      ) {
        return savedManual
      }
      const current = Number(vm.schedule_level)
      return vm.schedule_level_mode === 'manual' &&
        Number.isInteger(current) &&
        current >= 1 &&
        current <= 10
        ? current
        : 'auto'
    })(),
    weight: (() => {
      const raw = Number(vm.weight)
      const valid =
        Number.isInteger(raw) &&
        raw >= SLOT_WEIGHT_MIN &&
        raw <= SLOT_WEIGHT_MAX
      return {
        own: valid && raw !== DEFAULT_SLOT_WEIGHT,
        value: valid ? raw : DEFAULT_SLOT_WEIGHT,
      }
    })(),
    quota,
    hours: {
      own: !!vm.active_hours,
      start: vm.active_hours?.start || '08:00',
      end: vm.active_hours?.end || '22:00',
      days: vm.active_hours?.days?.length
        ? [...vm.active_hours.days]
        : ALL_DAYS,
      timezone: vm.active_hours?.timezone,
    },
  }
}

export function sortedDays(days: number[]): number[] {
  return [...days].sort((a, b) => a - b)
}

function sameDays(a: number[], b: number[]): boolean {
  const x = sortedDays(a)
  const y = sortedDays(b)
  return x.length === y.length && x.every((v, i) => v === y[i])
}

function sameHours(a: Draft['hours'], b: Draft['hours']): boolean {
  if (a.own !== b.own) return false
  if (!a.own) return true
  return a.start === b.start && a.end === b.end && sameDays(a.days, b.days)
}

export function dayPreset(days: number[]): DayPreset {
  if (sameDays(days, ALL_DAYS)) return 'all'
  if (sameDays(days, [1, 2, 3, 4, 5])) return 'weekday'
  if (sameDays(days, [0, 6])) return 'weekend'
  return 'custom'
}

export function patchOf(vm: Vm, draft: Draft): VmPatch {
  const body: VmPatch = {}
  const before = draftOf(vm)
  const knob = (
    key:
      | 'session_slots'
      | 'max_primary_sessions'
      | 'max_subagents_per_session'
      | 'max_concurrency'
      | 'max_rpm'
      | 'ws_warm_target'
      | 'max_sessions',
    next: Knob<number>,
    prev: Knob<number>
  ) => {
    if (next.own && (!prev.own || next.value !== prev.value)) {
      body[key] = next.value
    } else if (!next.own && prev.own) {
      body[key] = null
    }
  }
  if (!isCodexVm(vm)) {
    knob('session_slots', draft.seats, before.seats)
  }
  knob('max_primary_sessions', draft.primary, before.primary)
  knob('max_subagents_per_session', draft.subagents, before.subagents)
  knob('max_concurrency', draft.conc, before.conc)
  knob('max_rpm', draft.rpm, before.rpm)
  if (isCodexVm(vm)) knob('max_sessions', draft.sessions, before.sessions)
  if (isCodexVm(vm)) knob('ws_warm_target', draft.warm, before.warm)
  if (draft.level !== before.level) {
    body.schedule_level = draft.level === 'auto' ? null : draft.level
  }
  if (
    draft.weight.own &&
    (!before.weight.own || draft.weight.value !== before.weight.value)
  ) {
    body.weight = Math.min(
      SLOT_WEIGHT_MAX,
      Math.max(
        SLOT_WEIGHT_MIN,
        Math.round(Number(draft.weight.value) || DEFAULT_SLOT_WEIGHT)
      )
    )
  } else if (!draft.weight.own && before.weight.own) {
    body.weight = null
  }
  if (!sameHours(draft.hours, before.hours)) {
    body.active_hours = draft.hours.own
      ? {
          start: draft.hours.start,
          end: draft.hours.end,
          ...(draft.hours.timezone ? { timezone: draft.hours.timezone } : {}),
          ...(sameDays(draft.hours.days, ALL_DAYS)
            ? {}
            : { days: sortedDays(draft.hours.days) }),
        }
      : null
  }
  if (!isCodexVm(vm) || vm.openai_quota_inherited) {
    const next: VmQuotaOverride = {}
    for (const { key, kind } of quotaFieldsOf(vm)) {
      const k = draft.quota[key]
      if (!k.own) continue
      ;(next as Record<string, unknown>)[key] =
        kind === 'ratio'
          ? Number(k.value) / 100
          : kind === 'int'
            ? Math.min(
                DAILY_SESSION_LIMIT_MAX,
                Math.max(0, Math.round(Number(k.value) || 0))
              )
            : Boolean(k.value)
    }
    const prev = vm.quota_override || {}
    const same = quotaFieldsOf(vm).every(
      ({ key }) => (prev[key] ?? null) === (next[key] ?? null)
    )
    if (!same) body.quota_override = Object.keys(next).length ? next : null
  }
  return body
}

export function overrideCount(vm: Vm): number {
  const quota = Object.values(vm.quota_override || {}).filter(
    (v) => v != null
  ).length
  return (
    quota +
    Number(vm.session_slots_override === true) +
    Number(vm.max_primary_sessions_override === true) +
    Number(vm.max_subagents_per_session_override === true) +
    Number(vm.concurrency_override === true) +
    Number(vm.rpm_override === true) +
    Number(vm.max_sessions_override === true) +
    Number(isCodexVm(vm) && vm.ws_warm_target_override === true) +
    Number(
      typeof vm.weight === 'number' &&
        Number.isInteger(vm.weight) &&
        vm.weight >= SLOT_WEIGHT_MIN &&
        vm.weight <= SLOT_WEIGHT_MAX &&
        vm.weight !== DEFAULT_SLOT_WEIGHT
    ) +
    Number(!!vm.active_hours)
  )
}
