import type {
  DailySessionGateConfig,
  DailySessionTierKey,
  OpenAIQuotaPolicy,
} from '@/types/panel-vm'
import { validTimezone } from '@/lib/timezone'
import { cn } from '@/lib/utils'

export type Obj = Record<string, unknown>

export const DAILY_SESSION_TIERS = [
  'default',
  'pro',
  'max_5x',
  'max_20x',
  'team',
  'enterprise',
] as const

export const DAILY_SESSION_LIMIT_MAX = 100000
export const DAILY_SESSION_DEFAULT_TIMEZONE = 'UTC'

export const DAILY_SESSION_TIER_META: readonly {
  key: DailySessionTierKey
  label: string
  hint: string
}[] = [
  { key: 'default', label: '默认', hint: '未识别 / Free / 兜底账号' },
  { key: 'pro', label: 'Pro', hint: 'Claude Pro 账号' },
  {
    key: 'max_5x',
    label: 'Max 5x',
    hint: 'Claude Max 5x（及未标倍率 Max 账号）',
  },
  { key: 'max_20x', label: 'Max 20x', hint: 'Claude Max 20x 账号' },
  { key: 'team', label: 'Team', hint: 'Claude Team 账号' },
  { key: 'enterprise', label: 'Enterprise', hint: 'Claude Enterprise 账号' },
]

export const DAILY_SESSION_STEPS: [number, string][] = [
  [0, '不限'],
  [10, '10'],
  [20, '20'],
  [50, '50'],
  [100, '100'],
  [200, '200'],
]

const DAILY_SESSION_TIER_SET = new Set<string>(DAILY_SESSION_TIERS)
const DAILY_SESSION_GATE_KEYS = new Set([
  'enabled',
  'reset_timezone',
  'tier_limits',
])
const DAILY_SESSION_TIER_LABELS: Record<DailySessionTierKey, string> =
  Object.fromEntries(
    DAILY_SESSION_TIER_META.map((item) => [item.key, item.label])
  ) as Record<DailySessionTierKey, string>

export const OPENAI_DEFAULTS: OpenAIQuotaPolicy = {
  limit_5h: 1,
  limit_7d: 1,
  max_concurrency: 2,
  max_rpm: 0,
  max_sessions: 0,
}

export const OPENAI_SESSION_STEPS: [number, string][] = [
  [0, '不限'],
  [1, '1'],
  [2, '2'],
  [4, '4'],
  [8, '8'],
  [16, '16'],
  [32, '32'],
  [64, '64'],
  [128, '128'],
  [256, '256'],
]

export function numberOf(value: unknown, fallback: number): number {
  return Number.isFinite(Number(value)) ? Number(value) : fallback
}

export function recordOf(value: unknown): Obj {
  return value && typeof value === 'object' && !Array.isArray(value)
    ? (value as Obj)
    : {}
}

export function formatRpm(value: number): string {
  return value === 0 ? '不限' : `${value}`
}

export function normalizeDailySessionGate(
  raw: unknown
): DailySessionGateConfig {
  const gate = recordOf(raw)
  const rawLimits = recordOf(gate.tier_limits)
  const tier_limits = Object.fromEntries(
    DAILY_SESSION_TIERS.map((key) => {
      const value = rawLimits[key]
      const n =
        typeof value === 'number' && Number.isFinite(value)
          ? Math.min(DAILY_SESSION_LIMIT_MAX, Math.max(0, Math.round(value)))
          : 0
      return [key, n]
    })
  ) as Record<DailySessionTierKey, number>
  return {
    enabled: gate.enabled === true,
    reset_timezone:
      validTimezone(gate.reset_timezone) || DAILY_SESSION_DEFAULT_TIMEZONE,
    tier_limits,
  }
}

export function dailySessionGateError(quota: Obj): string | null {
  if (
    !Object.prototype.hasOwnProperty.call(quota, 'daily_session_gate') ||
    quota.daily_session_gate === undefined
  ) {
    return null
  }
  const raw = quota.daily_session_gate
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) {
    return '每日新会话闸门配置必须是对象'
  }
  const gate = raw as Obj
  for (const key of Object.keys(gate)) {
    if (!DAILY_SESSION_GATE_KEYS.has(key)) {
      return `每日新会话闸门包含未知字段：${key}`
    }
  }
  if (
    Object.prototype.hasOwnProperty.call(gate, 'enabled') &&
    typeof gate.enabled !== 'boolean'
  ) {
    return '每日新会话闸门启用状态必须是布尔值'
  }
  if (Object.prototype.hasOwnProperty.call(gate, 'reset_timezone')) {
    if (
      typeof gate.reset_timezone !== 'string' ||
      !validTimezone(gate.reset_timezone)
    ) {
      return '重置时区无效，请填写合法的 IANA 时区名称（例如 UTC、Asia/Shanghai）'
    }
  }
  if (Object.prototype.hasOwnProperty.call(gate, 'tier_limits')) {
    const rawLimits = gate.tier_limits
    if (
      !rawLimits ||
      typeof rawLimits !== 'object' ||
      Array.isArray(rawLimits)
    ) {
      return '每日新会话闸门的分档上限必须是对象'
    }
    for (const [key, value] of Object.entries(rawLimits as Obj)) {
      if (!DAILY_SESSION_TIER_SET.has(key)) {
        return `每日新会话闸门包含未知账号等级：${key}`
      }
      if (
        typeof value !== 'number' ||
        !Number.isInteger(value) ||
        value < 0 ||
        value > DAILY_SESSION_LIMIT_MAX
      ) {
        const label =
          DAILY_SESSION_TIER_LABELS[key as DailySessionTierKey] || key
        return `${label} 每日新会话上限须为 0–${DAILY_SESSION_LIMIT_MAX} 的整数（0 表示不限）`
      }
    }
  }
  return null
}

export function formatDailySessionGateSummary(raw: unknown): string {
  const gate = normalizeDailySessionGate(raw)
  if (!gate.enabled) return '已关闭'
  const configured = DAILY_SESSION_TIER_META.filter(
    ({ key }) => gate.tier_limits[key] > 0
  ).map(({ key, label }) => `${label} ${gate.tier_limits[key]}`)
  if (!configured.length) return `已开启 · 全部不限 · ${gate.reset_timezone}`
  return `${configured.join(' · ')} · ${gate.reset_timezone}`
}

export function openaiPolicy(
  source: Partial<OpenAIQuotaPolicy> | undefined
): OpenAIQuotaPolicy {
  return { ...OPENAI_DEFAULTS, ...source }
}
export function quotaDialogClass(kind: string, tall: boolean) {
  return cn(
    'max-h-[90dvh] overflow-hidden sm:max-w-2xl',
    tall && (kind === 'gates' || kind === 'daily_sessions')
      ? 'grid h-[90dvh] grid-rows-[auto_minmax(0,1fr)_auto]'
      : 'flex flex-col'
  )
}
