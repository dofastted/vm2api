import type {
  ClientSystemPolicy,
  IntraTierStrategy,
  JevProfile,
  PoolRole,
  PromptMaskMode,
  ProviderScope,
  SessionOverflowPolicy,
  SystemPromptMode,
  SystemPromptPreset,
} from '@/types/panel-pools'

// 读取分组池列表只需要这些；表单、校验和调度解释留在 pool-rules。

/** PRD v4 §4.2 & §7.3 锁定默认值（D1/D2/D3/D4）。 */
export const POOL_LOCKED_DEFAULTS = {
  enabled: true,
  exclusive_members: false, // D1: 允许 Anthropic CRAG VM 跨不同 Prompt 池复用（UI 强警告）
  provider_scope: 'anthropic' as ProviderScope,
  plan_tags: [] as string[],
  pool_role: 'standard' as PoolRole,
  sort_order: 0,
  fallback_pool_id: null as string | null,
  allow_cross_prompt_fallback: false,
  intra_tier_strategy: 'inherit' as IntraTierStrategy,
  session_queue_max: 16,
  session_queue_timeout_ms: 60000,
  queue_wait_ms: 15000,
  queue_max: 50,
  machine_sticky_enabled: true,
  machine_ttl_seconds: 604800, // 7 天
  session_sticky_enabled: true,
  session_ttl_seconds: 86400, // 24 小时
  session_overflow_policy: 'spill_immediately' as SessionOverflowPolicy, // D2: 满了就换
  session_busy_wait_ms: 0, // D2: 零干等
  unbound_idle_first_window_seconds: null as number | null,
  system_prompt_mode: 'inherit_global' as SystemPromptMode,
  system_prompt_preset: 'official_full' as SystemPromptPreset,
  system_prompt_text: '',
  client_system_policy: 'prepend_pool' as ClientSystemPolicy,
  jev_profile: 'inherit_global' as JevProfile,
  prompt_mask_mode: 'inherit' as PromptMaskMode,
  allowed_models: [] as string[],
} as const

export const UNBOUND_IDLE_FIRST_WINDOW_MIN_SECONDS = 0

export const UNBOUND_IDLE_FIRST_WINDOW_MAX_SECONDS = 86400

export function normalizeOptionalIdleFirstWindowSeconds(
  raw: unknown
): number | null {
  if (raw === undefined || raw === null || raw === '') return null
  if (typeof raw === 'string' && raw.trim() === '') return null
  const n = Number(raw)
  if (!Number.isFinite(n)) return null
  return Math.min(
    UNBOUND_IDLE_FIRST_WINDOW_MAX_SECONDS,
    Math.max(UNBOUND_IDLE_FIRST_WINDOW_MIN_SECONDS, Math.trunc(n))
  )
}

export const SYSTEM_PROMPT_MODE_LABELS: Record<SystemPromptMode, string> = {
  official: '官方提示词',
  zero_inject: '0注入',
  override: '自定义覆写',
  append: '尾部追加',
  passthrough: '原样透传',
  inherit_global: '继承全局',
}

/** 规范化分组池官方人设预设：退役的 `official_303` 读时自动归一化为 `official_full`。 */
export function normalizePoolPromptPreset(raw: unknown): SystemPromptPreset {
  const s = String(raw || '')
    .trim()
    .toLowerCase()
  if (
    s === 'official' ||
    s === 'official_prompt' ||
    s === 'prompt' ||
    s === 'agent_prompt' ||
    s === 'cc_prompt'
  ) {
    return 'official'
  }
  return 'official_full'
}

export function normalizeIntraTierStrategy(raw: unknown): IntraTierStrategy {
  if (raw == null) return 'inherit'
  const s = String(raw).trim().toLowerCase()
  if (!s || s === 'inherit') return 'inherit'
  if (s === 'fill') return 'fill'
  if (s === 'cache_first' || s === 'cache-first') return 'cache_first'
  if (s === 'ordered') return 'ordered'
  if (s === 'balanced' || s === 'round_robin') return 'balanced'
  if (s === 'least_inflight_swrr') return 'least_inflight_swrr'
  return POOL_LOCKED_DEFAULTS.intra_tier_strategy
}

export function normalizePromptMaskMode(raw: unknown): PromptMaskMode {
  const s = String(raw ?? '')
    .trim()
    .toLowerCase()
  if (s === 'on') return 'on'
  if (s === 'off') return 'off'
  return 'inherit'
}

export function normalizePromptMaskOverride(
  raw: unknown
): PromptMaskMode | null {
  if (raw == null) return null
  const s = String(raw).trim().toLowerCase()
  if (!s) return null
  if (s === 'on') return 'on'
  if (s === 'off') return 'off'
  if (s === 'inherit') return 'inherit'
  return null
}

/** 规范化 provider_scope，兼容别名 `gemini` -> `google`。 */
export function normalizeProviderScope(raw: string | undefined): ProviderScope {
  const s = String(raw || '')
    .trim()
    .toLowerCase()
  if (s === 'gemini' || s === 'google') return 'google'
  if (s === 'anthropic' || s === 'claude') return 'anthropic'
  if (s === 'openai' || s === 'codex') return 'openai'
  if (s === 'api') return 'api'
  return 'mixed'
}

/** PRD §4.2: openai / google 分组池不做池级 System Prompt 注入，强制锁定 passthrough。 */
export function isPromptLockedProvider(
  scope: ProviderScope | string | undefined
): boolean {
  const normalized = normalizeProviderScope(scope)
  return normalized === 'openai' || normalized === 'google'
}

export function defaultSystemPromptModeForProvider(
  scope: ProviderScope | string | undefined
): SystemPromptMode {
  return isPromptLockedProvider(scope) ? 'passthrough' : 'inherit_global'
}
