import type {
  ClientSystemPolicy,
  IntraTierStrategy,
  JevProfile,
  PoolNodeType,
  PoolRole,
  PromptMaskMode,
  ProviderScope,
  SchedulerExplainResponse,
  SchedulerPool,
  SchedulerPoolDraft,
  SchedulerPoolMember,
  SchedulerPoolMemberInput,
  ServiceTierPolicy,
  SessionOverflowPolicy,
  SystemPromptMode,
  SystemPromptPreset,
  ThinkingSignatureReplaceMode,
} from '@/types/panel-pools'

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
  session_overflow_policy: 'wait_then_spill' as SessionOverflowPolicy,
  session_busy_wait_ms: 5000,
  unbound_idle_first_window_seconds: null as number | null,
  system_prompt_mode: 'inherit_global' as SystemPromptMode,
  system_prompt_preset: 'official_full' as SystemPromptPreset,
  system_prompt_text: '',
  client_system_policy: 'prepend_pool' as ClientSystemPolicy,
  jev_profile: 'inherit_global' as JevProfile,
  prompt_mask_mode: 'inherit' as PromptMaskMode,
  thinking_signature_replace_mode: 'inherit' as ThinkingSignatureReplaceMode,
  service_tier_policy: 'follow_client' as ServiceTierPolicy,
  allowed_models: [] as string[],
} as const

export const SYSTEM_PROMPT_MAX_BYTES = 64 * 1024 // 64 KiB 非 v3 CRAG 预检上限
export const MACHINE_TTL_MIN_SECONDS = 60
export const MACHINE_TTL_MAX_SECONDS = 2592000 // 30 天
export const SESSION_TTL_MIN_SECONDS = 60
export const SESSION_TTL_MAX_SECONDS = 604800 // 7 天
export const SESSION_QUEUE_MAX_MIN = 1
export const SESSION_QUEUE_MAX_LIMIT = 128
export const SESSION_QUEUE_TIMEOUT_MIN_MS = 1000
export const SESSION_QUEUE_TIMEOUT_MAX_MS = 300000
export const POOL_QUEUE_WAIT_MIN_MS = 0
export const POOL_QUEUE_WAIT_MAX_MS = 600000
export const POOL_QUEUE_MAX_MIN = 1
export const POOL_QUEUE_MAX_LIMIT = 999
export const SESSION_BUSY_WAIT_MAX_MS = 30000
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
export const MAX_FALLBACK_DEPTH = 3

export const PRESET_PLAN_TAGS = [
  'max_20x',
  'max_5x',
  'pro',
  'team',
  'gemini_ultra',
  'gemini_pro',
  'free',
  'payg',
] as const

export const PROVIDER_SCOPE_LABELS: Record<ProviderScope, string> = {
  anthropic: 'Anthropic',
  openai: 'OpenAI',
  google: 'Google',
  api: 'API 直连',
  mixed: '混合',
}

export const POOL_ROLE_LABELS: Record<PoolRole, string> = {
  primary: '首选池',
  standard: '标准池',
  overflow: '溢出备用',
  downgrade: 'JEV 降级',
  dedicated: '专享池',
}

export const SYSTEM_PROMPT_MODE_LABELS: Record<SystemPromptMode, string> = {
  official: '官方提示词',
  zero_inject: '0注入',
  override: '自定义覆写',
  append: '尾部追加',
  passthrough: '原样透传',
  inherit_global: '继承全局',
}

export const SYSTEM_PROMPT_PRESET_LABELS: Record<SystemPromptPreset, string> = {
  official_full: 'official_full（完整官方提示词）',
  official: 'official（官方提示词 · 仅身份默认）',
}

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

export const CLIENT_SYSTEM_POLICY_LABELS: Record<ClientSystemPolicy, string> = {
  prepend_pool: '池文本前置（prepend_pool）',
  append_pool: '池文本后置 · 最优保 Cache（append_pool）',
  replace_client: '完全替换客户端 system（replace_client）',
}

export const INTRA_TIER_STRATEGY_LABELS: Record<IntraTierStrategy, string> = {
  inherit: '跟随全局（inherit · 沿用全局或对应平台默认策略）',
  balanced: '平衡（balanced · 同级按权重平滑分配）',
  quota_balanced: '按剩余额度平衡（同级优先把新会话分给余量多的账号）',
  fill: '填充（fill · 同级按高权重优先填满）',
  cache_first: '缓存优先（cache_first · 同级复用热缓存）',
  ordered: '固定顺序（ordered）',
  least_inflight_swrr: '平衡（旧 least_inflight_swrr 别名）',
}

export const INTRA_STRATEGIES = Object.keys(
  INTRA_TIER_STRATEGY_LABELS
) as IntraTierStrategy[]

export function normalizeIntraTierStrategy(raw: unknown): IntraTierStrategy {
  if (raw == null) return 'inherit'
  const s = String(raw).trim().toLowerCase()
  if (!s || s === 'inherit') return 'inherit'
  if (s === 'quota_balanced') return 'quota_balanced'
  if (s === 'fill') return 'fill'
  if (s === 'cache_first' || s === 'cache-first') return 'cache_first'
  if (s === 'ordered') return 'ordered'
  if (s === 'balanced' || s === 'round_robin') return 'balanced'
  if (s === 'least_inflight_swrr') return 'least_inflight_swrr'
  return POOL_LOCKED_DEFAULTS.intra_tier_strategy
}

export const SESSION_OVERFLOW_POLICY_LABELS: Record<
  SessionOverflowPolicy,
  string
> = {
  spill_immediately: '满了就换（spill_immediately）',
  wait_then_spill: '短等后切（wait_then_spill · 默认）',
  strict: '严格守槽（strict）',
}

export const JEV_PROFILE_LABELS: Record<JevProfile, string> = {
  inherit_global: '继承全局',
  enforce: '强制审查拦截',
  downgrade_only: '仅降级分流',
  bypass_trusted: '信任池豁免',
}

export const PROMPT_MASK_MODE_LABELS: Record<PromptMaskMode, string> = {
  inherit: '跟随下级 / 全局',
  on: '强制遮蔽（回传清除 + 扣除计费）',
  off: '关闭遮蔽（保留真实耗量）',
}

export const THINKING_SIGNATURE_REPLACE_MODE_LABELS: Record<
  ThinkingSignatureReplaceMode,
  string
> = {
  inherit: '跟随全局（遵循设置页开关与账号白名单）',
  on: '本池开启（0 注入请求随机替换思考签名）',
  off: '本池关闭（即使全局开启也不替换）',
}

export const SERVICE_TIER_POLICY_LABELS: Record<ServiceTierPolicy, string> = {
  follow_client: '跟随客户端（默认）',
  force_fast: '强制 Fast（priority）',
  force_standard: '强制 Standard（标准档）',
}

export function normalizeServiceTierPolicy(raw: unknown): ServiceTierPolicy {
  const s = String(raw ?? '')
    .trim()
    .toLowerCase()
  if (s === 'force_fast') return 'force_fast'
  if (s === 'force_standard') return 'force_standard'
  return 'follow_client'
}

export function normalizePromptMaskMode(raw: unknown): PromptMaskMode {
  const s = String(raw ?? '')
    .trim()
    .toLowerCase()
  if (s === 'on') return 'on'
  if (s === 'off') return 'off'
  return 'inherit'
}

export function normalizeThinkingSignatureReplaceMode(
  raw: unknown
): ThinkingSignatureReplaceMode {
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

export function toMemberInputs(
  members: SchedulerPoolMember[]
): SchedulerPoolMemberInput[] {
  return members.map((m, index) => ({
    node_type: m.node_type,
    node_id: m.node_id,
    enabled: m.enabled !== false,
    member_role: m.member_role === 'standby' ? 'standby' : 'active',
    weight_tier_override: m.weight_tier_override ?? null,
    sub_weight_override: m.sub_weight_override ?? null,
    prompt_mask_override: normalizePromptMaskOverride(m.prompt_mask_override),
    member_order: Number.isFinite(m.member_order) ? m.member_order : index,
  }))
}

export const NODE_TYPE_LABELS: Record<PoolNodeType, string> = {
  claude_vm: 'Claude VM',
  codex_vm: 'Codex VM',
  gemini_env: 'Gemini 邮箱',
  api_endpoint: 'API 渠道',
}

const utf8Encoder = new TextEncoder()

export function utf8ByteLength(text: string): number {
  return utf8Encoder.encode(text || '').length
}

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

export function createDefaultPoolDraft(
  overrides: Partial<SchedulerPoolDraft> = {}
): SchedulerPoolDraft {
  const provider_scope = normalizeProviderScope(
    overrides.provider_scope ?? POOL_LOCKED_DEFAULTS.provider_scope
  )
  const locked = isPromptLockedProvider(provider_scope)
  const base: SchedulerPoolDraft = {
    name: '',
    slug: '',
    description: '',
    enabled: POOL_LOCKED_DEFAULTS.enabled,
    exclusive_members: POOL_LOCKED_DEFAULTS.exclusive_members,
    provider_scope,
    plan_tags: [...POOL_LOCKED_DEFAULTS.plan_tags],
    pool_role: POOL_LOCKED_DEFAULTS.pool_role,
    sort_order: POOL_LOCKED_DEFAULTS.sort_order,
    fallback_pool_id: POOL_LOCKED_DEFAULTS.fallback_pool_id,
    allow_cross_prompt_fallback:
      POOL_LOCKED_DEFAULTS.allow_cross_prompt_fallback,
    intra_tier_strategy: POOL_LOCKED_DEFAULTS.intra_tier_strategy,
    session_queue_max: POOL_LOCKED_DEFAULTS.session_queue_max,
    session_queue_timeout_ms: POOL_LOCKED_DEFAULTS.session_queue_timeout_ms,
    queue_wait_ms: POOL_LOCKED_DEFAULTS.queue_wait_ms,
    queue_max: POOL_LOCKED_DEFAULTS.queue_max,
    machine_sticky_enabled: POOL_LOCKED_DEFAULTS.machine_sticky_enabled,
    machine_ttl_seconds: POOL_LOCKED_DEFAULTS.machine_ttl_seconds,
    session_sticky_enabled: POOL_LOCKED_DEFAULTS.session_sticky_enabled,
    session_ttl_seconds: POOL_LOCKED_DEFAULTS.session_ttl_seconds,
    session_busy_wait_ms: POOL_LOCKED_DEFAULTS.session_busy_wait_ms,
    session_overflow_policy: POOL_LOCKED_DEFAULTS.session_overflow_policy,
    unbound_idle_first_window_seconds:
      POOL_LOCKED_DEFAULTS.unbound_idle_first_window_seconds,
    system_prompt_mode: defaultSystemPromptModeForProvider(provider_scope),
    system_prompt_preset: POOL_LOCKED_DEFAULTS.system_prompt_preset,
    system_prompt_text: '',
    client_system_policy: POOL_LOCKED_DEFAULTS.client_system_policy,
    jev_profile: POOL_LOCKED_DEFAULTS.jev_profile,
    prompt_mask_mode: POOL_LOCKED_DEFAULTS.prompt_mask_mode,
    thinking_signature_replace_mode:
      POOL_LOCKED_DEFAULTS.thinking_signature_replace_mode,
    service_tier_policy: POOL_LOCKED_DEFAULTS.service_tier_policy,
    allowed_models: [...POOL_LOCKED_DEFAULTS.allowed_models],
  }
  const mergedMode = locked
    ? 'passthrough'
    : (overrides.system_prompt_mode ?? base.system_prompt_mode)
  const merged: SchedulerPoolDraft = {
    ...base,
    ...overrides,
    provider_scope,
    allowed_models: normalizePoolAllowedModelsList(
      overrides.allowed_models ?? base.allowed_models
    ),
    system_prompt_preset: normalizePoolPromptPreset(
      overrides.system_prompt_preset ?? base.system_prompt_preset
    ),
    prompt_mask_mode: locked
      ? 'off'
      : normalizePromptMaskMode(
          overrides.prompt_mask_mode ?? base.prompt_mask_mode
        ),
    thinking_signature_replace_mode:
      locked || mergedMode !== 'zero_inject'
        ? 'inherit'
        : normalizeThinkingSignatureReplaceMode(
            overrides.thinking_signature_replace_mode ??
              base.thinking_signature_replace_mode
          ),
    service_tier_policy:
      provider_scope === 'openai'
        ? normalizeServiceTierPolicy(
            overrides.service_tier_policy ?? base.service_tier_policy
          )
        : 'follow_client',
  }
  if (locked) {
    merged.system_prompt_mode = 'passthrough'
    merged.system_prompt_text = ''
  }
  return merged
}

export function poolToDraft(pool: SchedulerPool): SchedulerPoolDraft {
  const scope = normalizeProviderScope(pool.provider_scope)
  const locked = isPromptLockedProvider(scope)
  return {
    name: pool.name || '',
    slug: pool.slug || '',
    description: pool.description || '',
    enabled: pool.enabled !== false,
    exclusive_members: Boolean(pool.exclusive_members),
    provider_scope: scope,
    plan_tags: Array.isArray(pool.plan_tags) ? [...pool.plan_tags] : [],
    pool_role: pool.pool_role || 'standard',
    sort_order: Number(pool.sort_order ?? 0),
    fallback_pool_id: pool.fallback_pool_id ?? null,
    allow_cross_prompt_fallback: Boolean(pool.allow_cross_prompt_fallback),
    intra_tier_strategy: normalizeIntraTierStrategy(pool.intra_tier_strategy),
    session_queue_max: Number(
      pool.session_queue_max ?? POOL_LOCKED_DEFAULTS.session_queue_max
    ),
    session_queue_timeout_ms: Number(
      pool.session_queue_timeout_ms ??
        POOL_LOCKED_DEFAULTS.session_queue_timeout_ms
    ),
    queue_wait_ms: Number(
      pool.queue_wait_ms ?? POOL_LOCKED_DEFAULTS.queue_wait_ms
    ),
    queue_max: Number(pool.queue_max ?? POOL_LOCKED_DEFAULTS.queue_max),
    machine_sticky_enabled: pool.machine_sticky_enabled !== false,
    machine_ttl_seconds: Number(
      pool.machine_ttl_seconds ?? POOL_LOCKED_DEFAULTS.machine_ttl_seconds
    ),
    session_sticky_enabled: pool.session_sticky_enabled !== false,
    session_ttl_seconds: Number(
      pool.session_ttl_seconds ?? POOL_LOCKED_DEFAULTS.session_ttl_seconds
    ),
    session_busy_wait_ms: Number(
      pool.session_busy_wait_ms ?? POOL_LOCKED_DEFAULTS.session_busy_wait_ms
    ),
    session_overflow_policy:
      pool.session_overflow_policy ||
      POOL_LOCKED_DEFAULTS.session_overflow_policy,
    unbound_idle_first_window_seconds: normalizeOptionalIdleFirstWindowSeconds(
      pool.unbound_idle_first_window_seconds
    ),
    system_prompt_mode: locked
      ? 'passthrough'
      : pool.system_prompt_mode || defaultSystemPromptModeForProvider(scope),
    system_prompt_preset: normalizePoolPromptPreset(pool.system_prompt_preset),
    system_prompt_text: locked ? '' : pool.system_prompt_text || '',
    client_system_policy: pool.client_system_policy || 'prepend_pool',
    jev_profile: pool.jev_profile || 'inherit_global',
    prompt_mask_mode: locked
      ? 'off'
      : normalizePromptMaskMode(pool.prompt_mask_mode),
    thinking_signature_replace_mode:
      locked || pool.system_prompt_mode !== 'zero_inject'
        ? 'inherit'
        : normalizeThinkingSignatureReplaceMode(
            pool.thinking_signature_replace_mode
          ),
    service_tier_policy:
      scope === 'openai'
        ? normalizeServiceTierPolicy(pool.service_tier_policy)
        : 'follow_client',
    allowed_models: normalizePoolAllowedModelsList(pool.allowed_models),
  }
}

export function slugifyPoolName(name: string): string {
  const ascii = name
    .trim()
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, '-')
    .replace(/^-+|-+$/g, '')
  return ascii || 'pool'
}

export type PoolPromptValidation = {
  ok: boolean
  code?:
    'pool_prompt_unsupported_provider' | 'prompt_too_large' | 'prompt_empty'
  message?: string
  bytes: number
}

export function validatePoolPromptPolicy(input: {
  provider_scope: ProviderScope | string
  system_prompt_mode: SystemPromptMode
  system_prompt_text?: string
}): PoolPromptValidation {
  const bytes = utf8ByteLength(input.system_prompt_text || '')
  if (
    isPromptLockedProvider(input.provider_scope) &&
    input.system_prompt_mode !== 'passthrough'
  ) {
    return {
      ok: false,
      code: 'pool_prompt_unsupported_provider',
      message:
        'OpenAI / Google 分组池不使用 System Prompt 注入，必须锁定为原样透传（passthrough）',
      bytes,
    }
  }
  if (
    (input.system_prompt_mode === 'override' ||
      input.system_prompt_mode === 'append') &&
    bytes > SYSTEM_PROMPT_MAX_BYTES
  ) {
    return {
      ok: false,
      code: 'prompt_too_large',
      message: `提示词正文超出非 v3 CRAG 64 KiB 上限（当前 ${bytes.toLocaleString()} 字节）`,
      bytes,
    }
  }
  if (
    (input.system_prompt_mode === 'override' ||
      input.system_prompt_mode === 'append') &&
    !String(input.system_prompt_text || '').trim()
  ) {
    return {
      ok: false,
      code: 'prompt_empty',
      message: '自定义覆写 / 尾部追加模式下提示词正文不能为空',
      bytes,
    }
  }
  return { ok: true, bytes }
}

export function buildPoolPayload(
  draft: SchedulerPoolDraft
): Record<string, unknown> {
  const scope = normalizeProviderScope(draft.provider_scope)
  const locked = isPromptLockedProvider(scope)
  const name = draft.name.trim()
  if (!name) throw new Error('分组池名称不能为空')
  const mode: SystemPromptMode = locked
    ? 'passthrough'
    : draft.system_prompt_mode
  const text = locked ? '' : draft.system_prompt_text || ''
  const promptCheck = validatePoolPromptPolicy({
    provider_scope: scope,
    system_prompt_mode: mode,
    system_prompt_text: text,
  })
  if (!promptCheck.ok) throw new Error(promptCheck.message || 'Prompt 策略无效')

  const machineTtl = clampInt(
    draft.machine_ttl_seconds,
    MACHINE_TTL_MIN_SECONDS,
    MACHINE_TTL_MAX_SECONDS,
    POOL_LOCKED_DEFAULTS.machine_ttl_seconds
  )
  const sessionTtl = clampInt(
    draft.session_ttl_seconds,
    SESSION_TTL_MIN_SECONDS,
    SESSION_TTL_MAX_SECONDS,
    POOL_LOCKED_DEFAULTS.session_ttl_seconds
  )
  const sessionBusyWait =
    draft.session_overflow_policy === 'spill_immediately'
      ? 0
      : clampInt(
          draft.session_busy_wait_ms,
          0,
          SESSION_BUSY_WAIT_MAX_MS,
          POOL_LOCKED_DEFAULTS.session_busy_wait_ms
        )

  return {
    name,
    slug: draft.slug.trim() || slugifyPoolName(name),
    description: draft.description.trim(),
    enabled: draft.enabled,
    exclusive_members: draft.exclusive_members,
    provider_scope: scope,
    plan_tags: [
      ...new Set(draft.plan_tags.map((t) => t.trim()).filter(Boolean)),
    ],
    pool_role: draft.pool_role,
    sort_order: Number.isFinite(draft.sort_order)
      ? Math.trunc(draft.sort_order)
      : 0,
    fallback_pool_id: draft.fallback_pool_id?.trim() || null,
    allow_cross_prompt_fallback: locked
      ? false
      : Boolean(draft.allow_cross_prompt_fallback),
    intra_tier_strategy: normalizeIntraTierStrategy(draft.intra_tier_strategy),
    session_queue_max: clampInt(
      draft.session_queue_max,
      SESSION_QUEUE_MAX_MIN,
      SESSION_QUEUE_MAX_LIMIT,
      POOL_LOCKED_DEFAULTS.session_queue_max
    ),
    session_queue_timeout_ms: clampInt(
      draft.session_queue_timeout_ms,
      SESSION_QUEUE_TIMEOUT_MIN_MS,
      SESSION_QUEUE_TIMEOUT_MAX_MS,
      POOL_LOCKED_DEFAULTS.session_queue_timeout_ms
    ),
    queue_wait_ms: clampInt(
      draft.queue_wait_ms,
      POOL_QUEUE_WAIT_MIN_MS,
      POOL_QUEUE_WAIT_MAX_MS,
      POOL_LOCKED_DEFAULTS.queue_wait_ms
    ),
    queue_max: clampInt(
      draft.queue_max,
      POOL_QUEUE_MAX_MIN,
      POOL_QUEUE_MAX_LIMIT,
      POOL_LOCKED_DEFAULTS.queue_max
    ),
    machine_sticky_enabled: draft.machine_sticky_enabled,
    machine_ttl_seconds: machineTtl,
    session_sticky_enabled: draft.session_sticky_enabled,
    session_ttl_seconds: sessionTtl,
    session_overflow_policy: draft.session_overflow_policy,
    session_busy_wait_ms: sessionBusyWait,
    unbound_idle_first_window_seconds: normalizeOptionalIdleFirstWindowSeconds(
      draft.unbound_idle_first_window_seconds
    ),
    system_prompt_mode: mode,
    system_prompt_preset: normalizePoolPromptPreset(draft.system_prompt_preset),
    system_prompt_text: text,
    client_system_policy: draft.client_system_policy,
    jev_profile: draft.jev_profile,
    prompt_mask_mode: locked
      ? 'off'
      : normalizePromptMaskMode(draft.prompt_mask_mode),
    thinking_signature_replace_mode:
      locked || mode !== 'zero_inject'
        ? 'inherit'
        : normalizeThinkingSignatureReplaceMode(
            draft.thinking_signature_replace_mode
          ),
    service_tier_policy:
      scope === 'openai'
        ? normalizeServiceTierPolicy(draft.service_tier_policy)
        : 'follow_client',
    allowed_models: normalizePoolAllowedModelsList(draft.allowed_models),
  }
}

function clampInt(
  value: number,
  min: number,
  max: number,
  fallback: number
): number {
  if (!Number.isFinite(value)) return fallback
  return Math.min(max, Math.max(min, Math.round(value)))
}

export type TtlUnit = 'minutes' | 'hours' | 'days'

export const TTL_UNIT_SECONDS: Record<TtlUnit, number> = {
  minutes: 60,
  hours: 3600,
  days: 86400,
}

export const TTL_UNIT_LABELS: Record<TtlUnit, string> = {
  minutes: '分钟',
  hours: '小时',
  days: '天',
}

export function ttlPartsToSeconds(value: number, unit: TtlUnit): number {
  const n = Number(value)
  if (!Number.isFinite(n) || n <= 0) return 0
  return Math.round(n * TTL_UNIT_SECONDS[unit])
}

export function secondsToTtlParts(
  seconds: number,
  preferredUnit?: TtlUnit
): { value: number; unit: TtlUnit } {
  const s = Math.max(60, Math.round(Number(seconds) || 60))
  if (preferredUnit && s % TTL_UNIT_SECONDS[preferredUnit] === 0) {
    return {
      value: s / TTL_UNIT_SECONDS[preferredUnit],
      unit: preferredUnit,
    }
  }
  if (s % 86400 === 0) return { value: s / 86400, unit: 'days' }
  if (s % 3600 === 0) return { value: s / 3600, unit: 'hours' }
  return { value: Math.max(1, Math.round(s / 60)), unit: 'minutes' }
}

export function formatTtlLabel(seconds: number): string {
  const s = Math.max(0, Math.round(Number(seconds) || 0))
  if (s === 0) return '0 秒'
  if (s < 60) return `${s} 秒`
  if (s === 86400) return '24 小时'
  if (s % 86400 === 0) return `${s / 86400} 天`
  if (s % 3600 === 0) return `${s / 3600} 小时`
  if (s > 86400) {
    const days = Math.floor(s / 86400)
    const hours = Math.round((s % 86400) / 3600)
    return hours > 0 ? `${days} 天 ${hours} 小时` : `${days} 天`
  }
  if (s > 3600) {
    const hours = Math.floor(s / 3600)
    const mins = Math.round((s % 3600) / 60)
    return mins > 0 ? `${hours} 小时 ${mins} 分钟` : `${hours} 小时`
  }
  return `${Math.round(s / 60)} 分钟`
}

export type MemberConflictResult =
  | { level: 'ok' }
  | {
      level: 'warning'
      reason: 'crag_cross_prompt'
      conflictingPools: Array<{
        id: string
        name: string
        system_prompt_mode: SystemPromptMode
      }>
      message: string
    }
  | {
      level: 'blocked'
      reason:
        'exclusive_target' | 'exclusive_other' | 'cli_node_prompt_conflict'
      conflictingPools: Array<{
        id: string
        name: string
        system_prompt_mode: SystemPromptMode
      }>
      message: string
    }

export function nodeKeyOf(nodeType: PoolNodeType | string, nodeId: string) {
  return `${nodeType}:${nodeId}`
}

export function analyzeMemberConflicts(params: {
  targetPool: Pick<
    SchedulerPool,
    | 'id'
    | 'enabled'
    | 'exclusive_members'
    | 'provider_scope'
    | 'system_prompt_mode'
  >
  candidate: {
    node_type: PoolNodeType
    node_id: string
    runtime_kind?:
      'crag' | 'cli-node' | 'codex' | 'gemini' | 'api' | string | null
    dataplane?: string | null
  }
  allPools: SchedulerPool[]
}): MemberConflictResult {
  const { targetPool, candidate, allPools } = params
  const otherHolders = allPools.filter((pool) => {
    if (pool.id === targetPool.id) return false
    const inMembers = (pool.members || []).some(
      (m) =>
        m.node_type === candidate.node_type &&
        m.node_id === candidate.node_id &&
        m.enabled !== false
    )
    const inVmIds =
      (candidate.node_type === 'claude_vm' ||
        candidate.node_type === 'codex_vm') &&
      (pool.vm_ids || []).includes(candidate.node_id)
    return inMembers || inVmIds
  })

  if (otherHolders.length === 0) return { level: 'ok' }

  if (targetPool.exclusive_members) {
    return {
      level: 'blocked',
      reason: 'exclusive_target',
      conflictingPools: otherHolders.map((p) => ({
        id: p.id,
        name: p.name,
        system_prompt_mode: p.system_prompt_mode,
      })),
      message: `本池已开启成员独占（exclusive_members），节点已属于：${otherHolders.map((p) => p.name).join('、')}`,
    }
  }

  const exclusiveOwners = otherHolders.filter((p) => p.exclusive_members)
  if (exclusiveOwners.length > 0) {
    return {
      level: 'blocked',
      reason: 'exclusive_other',
      conflictingPools: exclusiveOwners.map((p) => ({
        id: p.id,
        name: p.name,
        system_prompt_mode: p.system_prompt_mode,
      })),
      message: `该节点已被独占池占用：${exclusiveOwners.map((p) => p.name).join('、')}`,
    }
  }

  if (
    candidate.node_type === 'claude_vm' &&
    !isPromptLockedProvider(targetPool.provider_scope)
  ) {
    const promptConflictPools = otherHolders.filter(
      (p) =>
        p.enabled !== false &&
        !isPromptLockedProvider(p.provider_scope) &&
        p.system_prompt_mode !== targetPool.system_prompt_mode
    )
    if (promptConflictPools.length > 0) {
      const isCrag =
        candidate.runtime_kind === 'crag' || candidate.dataplane === 'crag'
      const summary = promptConflictPools
        .map(
          (p) =>
            `${p.name}（${SYSTEM_PROMPT_MODE_LABELS[p.system_prompt_mode] || p.system_prompt_mode}）`
        )
        .join('、')
      if (!isCrag) {
        return {
          level: 'blocked',
          reason: 'cli_node_prompt_conflict',
          conflictingPools: promptConflictPools.map((p) => ({
            id: p.id,
            name: p.name,
            system_prompt_mode: p.system_prompt_mode,
          })),
          message: `旧式 cli-node 容器槽禁止同时加入不同 System Prompt 模式的启用池（冲突池：${summary}）`,
        }
      }
      return {
        level: 'warning',
        reason: 'crag_cross_prompt',
        conflictingPools: promptConflictPools.map((p) => ({
          id: p.id,
          name: p.name,
          system_prompt_mode: p.system_prompt_mode,
        })),
        message: `风控警告：该 Anthropic CRAG VM 已在 ${summary} 中，与本池「${SYSTEM_PROMPT_MODE_LABELS[targetPool.system_prompt_mode]}」不同。系统允许复用（D1），请确认同号跨提示词风控。`,
      }
    }
  }

  return { level: 'ok' }
}

export type FallbackValidation = {
  ok: boolean
  warning?: string
  error?: string
  chain: string[]
}

export function validateFallbackPool(params: {
  sourcePool: Pick<
    SchedulerPool,
    | 'id'
    | 'provider_scope'
    | 'system_prompt_mode'
    | 'allow_cross_prompt_fallback'
  >
  nextFallbackPoolId: string | null
  allPools: SchedulerPool[]
}): FallbackValidation {
  const { sourcePool, nextFallbackPoolId, allPools } = params
  if (!nextFallbackPoolId) return { ok: true, chain: [sourcePool.id] }
  if (nextFallbackPoolId === sourcePool.id) {
    return {
      ok: false,
      error: 'Fallback 目标不能指向自身',
      chain: [sourcePool.id],
    }
  }
  const byId = new Map(allPools.map((p) => [p.id, p]))
  const target = byId.get(nextFallbackPoolId)
  if (!target) {
    return {
      ok: false,
      error: `未找到 Fallback 目标池：${nextFallbackPoolId}`,
      chain: [sourcePool.id],
    }
  }

  const chain = [sourcePool.id]
  let cur: string | null = nextFallbackPoolId
  while (cur) {
    if (chain.includes(cur)) {
      return {
        ok: false,
        error: `检测到 Fallback 环形引用：${[...chain, cur].join(' → ')}`,
        chain: [...chain, cur],
      }
    }
    chain.push(cur)
    if (chain.length > MAX_FALLBACK_DEPTH) {
      return {
        ok: false,
        error: `Fallback 链长度不能超过 ${MAX_FALLBACK_DEPTH} 层（当前 ${chain.length} 层）`,
        chain,
      }
    }
    cur = byId.get(cur)?.fallback_pool_id ?? null
  }

  const involvesAnthropic =
    !isPromptLockedProvider(sourcePool.provider_scope) &&
    !isPromptLockedProvider(target.provider_scope)
  if (
    involvesAnthropic &&
    sourcePool.system_prompt_mode !== target.system_prompt_mode
  ) {
    const desc = `目标池「${target.name}」的 Prompt 模式为「${SYSTEM_PROMPT_MODE_LABELS[target.system_prompt_mode]}」，与本池「${SYSTEM_PROMPT_MODE_LABELS[sourcePool.system_prompt_mode]}」不一致`
    if (!sourcePool.allow_cross_prompt_fallback) {
      return {
        ok: false,
        error: `${desc}；默认禁止跨 Prompt 回落，请勾选「允许跨 Prompt 模式 Fallback」或改选同策略池`,
        chain,
      }
    }
    return {
      ok: true,
      warning: `注意：${desc}，跨池回落时请求将切换为目标池的 Prompt 策略。`,
      chain,
    }
  }

  return { ok: true, chain }
}

const AFFINITY_WHY_LABELS: Record<
  string,
  { label: string; tone: 'ok' | 'caution' | 'warn' | 'neutral' }
> = {
  SessionHit: { label: '会话 1:1 粘性命中', tone: 'ok' },
  SessionHitAfterWait: { label: '会话短等后命中原节点', tone: 'ok' },
  SessionSpillBusy: { label: '会话绑定节点满载 → 满了就换', tone: 'caution' },
  SessionNodeUnavailable: { label: '会话原节点不可用 → 重选', tone: 'warn' },
  SubagentFollowParent: { label: '子 Agent 跟随父会话节点', tone: 'ok' },
  MachineHomeHit: { label: '设备 1 周粘性权重 1 命中', tone: 'ok' },
  MachineHomeCapacitySpill: {
    label: '设备主节点满载 → 零冷却溢出（保主绑定）',
    tone: 'caution',
  },
  MachineHomeUnavailable: { label: '设备主节点不可用 → 重定锚', tone: 'warn' },
  TierRanked: { label: '按权重等级优选分配', tone: 'neutral' },
  AdminPinned: { label: '管理面定向诊断直达', tone: 'neutral' },
}

const EXCLUDED_REASON_LABELS: Record<string, string> = {
  schedulable_false: '已关闭调度',
  unschedulable: '不可调度（故障/吊销）',
  active_hours: '不在工作时段',
  active_hours_outside: '不在工作时段',
  model_unsupported: '不支持该模型',
  cooldown: '冷却中',
  model_cooldown: '单模型冷却中',
  node_cooldown: '节点冷却中',
  quota_exhausted: '配额已达硬上限 (≥95%)',
  host_memory_pressure: '宿主机内存压力',
  proxy_not_ready: '出口代理未就绪',
  circuit_open: '熔断开启',
  excluded: '尝试排除列表',
  key_scope: '超出 API Key 权限范围',
  tenant_mismatch: '租户隔离不匹配',
  member_disabled: '池成员已停用',
  capacity_full: '请求/会话占位已满',
  new_session_blocked: '暂停接新会话（每日上限 / 保护区）',
  new_sessions_blocked: '暂停接新会话（每日上限 / 保护区）',
  daily_session_limit: '今日新会话上限',
  daily_image_limit: '今日生图上限',
}

export function formatAffinityWhy(why: string | null | undefined): {
  label: string
  tone: 'ok' | 'caution' | 'warn' | 'neutral'
} {
  const key = String(why || '').trim()
  if (!key) return { label: '按权重等级分配', tone: 'neutral' }
  return AFFINITY_WHY_LABELS[key] ?? { label: key, tone: 'neutral' }
}

export function formatExcludedReason(reason: string): string {
  const key = String(reason || '').trim()
  return EXCLUDED_REASON_LABELS[key] ?? key
}

export type FormattedExplainSummary = {
  resolvedPoolLabel: string
  selectedNodeLabel: string
  affinityLabel: string
  affinityTone: 'ok' | 'caution' | 'warn' | 'neutral'
  gateLabel: string
  gateTone: 'ok' | 'caution' | 'warn'
  jevLabel: string
  jevTone: 'ok' | 'caution' | 'bad' | 'neutral'
  promptLabel: string
  orderCount: number
  excludedCount: number
  excludedItems: Array<{
    node_key: string
    pool_id?: string
    reasonCode: string
    reasonLabel: string
    detail?: string
  }>
}

export function formatExplainSummary(
  resp: SchedulerExplainResponse
): FormattedExplainSummary {
  const resolvedPoolLabel = resp.resolved_pool_name
    ? `${resp.resolved_pool_name} (${resp.resolved_pool_id || '—'})`
    : resp.resolved_pool_id || '未命中池'

  const selectedNodeLabel = resp.selected_node
    ? `${resp.selected_node.name || resp.selected_node.node_key}${
        resp.selected_node.effective_weight_tier != null
          ? ` · T${resp.selected_node.effective_weight_tier}`
          : ''
      }${resp.selected_node.stood_in ? ' · 临时替补' : ''}`
    : resp.error?.message || '无可用节点'

  const aff = formatAffinityWhy(resp.affinity?.why)

  const gate = resp.session_gate
  let gateLabel = '空闲（无需排队）'
  let gateTone: 'ok' | 'caution' | 'warn' = 'ok'
  if (gate?.held || gate?.would_wait) {
    const depth = gate.queue_depth ?? 0
    const max = gate.queue_max ?? POOL_LOCKED_DEFAULTS.session_queue_max
    gateLabel = `持有中 · FIFO 排队 ${depth}/${max}（模拟只读不阻塞）`
    gateTone = depth >= max ? 'warn' : 'caution'
  }

  const jevLabel = resp.jev_profile
    ? JEV_PROFILE_LABELS[resp.jev_profile as JevProfile] || resp.jev_profile
    : '继承全局'
  const jevTone: 'ok' | 'caution' | 'bad' | 'neutral' = 'neutral'

  let promptLabel = '原样透传（无注入）'
  if (resp.prompt_policy?.mode) {
    const mode = resp.prompt_policy.mode
    const m =
      mode === 'custom'
        ? '自定义模板（全局）'
        : SYSTEM_PROMPT_MODE_LABELS[mode] || mode
    promptLabel =
      resp.prompt_policy.applies === false
        ? `${m}（当前节点非 Anthropic，恒透传）`
        : m
  }

  const excludedItems = (resp.excluded || []).map((item) => ({
    node_key: item.node_key,
    pool_id: item.pool_id,
    reasonCode: item.reason,
    reasonLabel: formatExcludedReason(item.reason),
    detail: item.detail,
  }))

  return {
    resolvedPoolLabel,
    selectedNodeLabel,
    affinityLabel: aff.label,
    affinityTone: aff.tone,
    gateLabel,
    gateTone,
    jevLabel,
    jevTone,
    promptLabel,
    orderCount: (resp.order || []).length,
    excludedCount: excludedItems.length,
    excludedItems,
  }
}

export function poolSummaryMetrics(pool: SchedulerPool) {
  const m = pool.metrics || {}
  const totalMembers =
    m.total_members ??
    pool.total_members ??
    pool.members?.length ??
    pool.vm_ids?.length ??
    0
  const healthyMembers =
    m.healthy_members ??
    pool.healthy_members ??
    (pool.members
      ? pool.members.filter(
          (item) =>
            item.availability_state === 'available' ||
            (item.availability_state == null &&
              item.enabled !== false &&
              item.healthy !== false)
        ).length
      : totalMembers)
  const restrictedMembers = pool.members
    ? pool.members.filter(
        (item) =>
          item.availability_state !== 'unavailable' &&
          item.enabled !== false &&
          item.healthy !== false &&
          Boolean(item.restricted || (item.restrict_reasons?.length ?? 0) > 0)
      ).length
    : 0
  const unavailableMembers = Math.max(0, totalMembers - healthyMembers)
  const inflight =
    m.inflight ??
    pool.inflight ??
    (pool.members || []).reduce(
      (acc, item) => acc + (Number(item.inflight) || 0),
      0
    )
  const maxConcurrency =
    m.max_concurrency ??
    pool.max_concurrency ??
    (pool.members || []).reduce(
      (acc, item) => acc + (Number(item.max_concurrency) || 0),
      0
    )
  const boundKeysCount =
    m.bound_keys_count ?? pool.bound_keys_count ?? pool.bound_keys?.length ?? 0
  const activeBoundKeysCount =
    m.active_bound_keys_count ??
    pool.active_bound_keys_count ??
    (pool.bound_keys
      ? pool.bound_keys.filter((k) => k.status !== 'disabled').length
      : boundKeysCount)

  return {
    totalMembers,
    healthyMembers,
    restrictedMembers,
    unavailableMembers,
    inflight,
    maxConcurrency,
    concurrencyPct:
      maxConcurrency > 0
        ? Math.min(100, Math.round((inflight / maxConcurrency) * 100))
        : 0,
    machineHitRate: m.machine_sticky_hit_rate_1h ?? null,
    sessionHitRate: m.session_sticky_hit_rate_1h ?? null,
    spillRate: m.spill_rate_1h ?? null,
    boundKeysCount,
    activeBoundKeysCount,
  }
}

function clampPoolStickyTtl(
  raw: unknown,
  min: number,
  max: number,
  fallback: number
): number {
  if (
    raw === undefined ||
    raw === null ||
    raw === '' ||
    typeof raw === 'boolean'
  ) {
    return fallback
  }
  const n = Number(raw)
  if (!Number.isFinite(n)) return fallback
  return Math.min(max, Math.max(min, Math.trunc(n)))
}

export function resolveGlobalStickyPoolDefaults(
  routing: Record<string, unknown> | null | undefined
): Pick<SchedulerPoolDraft, 'machine_ttl_seconds' | 'session_ttl_seconds'> {
  const rawSticky = routing?.sticky
  const sticky =
    rawSticky && typeof rawSticky === 'object' && !Array.isArray(rawSticky)
      ? (rawSticky as Record<string, unknown>)
      : {}
  return {
    machine_ttl_seconds: clampPoolStickyTtl(
      sticky.machine_ttl_seconds ?? sticky.device_ttl_seconds,
      MACHINE_TTL_MIN_SECONDS,
      MACHINE_TTL_MAX_SECONDS,
      POOL_LOCKED_DEFAULTS.machine_ttl_seconds
    ),
    session_ttl_seconds: clampPoolStickyTtl(
      sticky.session_ttl_seconds ?? sticky.ttl_seconds,
      SESSION_TTL_MIN_SECONDS,
      SESSION_TTL_MAX_SECONDS,
      POOL_LOCKED_DEFAULTS.session_ttl_seconds
    ),
  }
}

export const POOL_MODEL_TOKEN_ANTHROPIC_NEW = '@anthropic:new'
export const POOL_MODEL_TOKEN_ANTHROPIC_LEGACY = '@anthropic:legacy'

export type PoolModelPreset =
  'all' | 'anthropic_new' | 'anthropic_legacy' | 'custom'

const BARE_CLAUDE_ALIASES: Record<string, string> = {
  sonnet: 'claude-sonnet-5-5',
  opus: 'claude-opus-5',
  haiku: 'claude-haiku-4-5-20251001',
  fable: 'claude-fable-5',
}

export function normalizePoolAllowedModelsList(
  raw: readonly string[] | null | undefined
): string[] {
  if (!Array.isArray(raw)) return []
  const seen = new Set<string>()
  const out: string[] = []
  for (const item of raw) {
    const trimmed = String(item ?? '').trim()
    if (!trimmed) continue
    const lower = trimmed.toLowerCase()
    const normalized =
      lower === POOL_MODEL_TOKEN_ANTHROPIC_NEW ||
      lower === POOL_MODEL_TOKEN_ANTHROPIC_LEGACY
        ? lower
        : trimmed
    const key = normalized.toLowerCase()
    if (seen.has(key)) continue
    seen.add(key)
    out.push(normalized)
  }
  return out
}

function canonicalizePoolModelId(raw: string): string {
  const trimmed = String(raw || '').trim()
  if (!trimmed) return ''
  const bare = trimmed.split('/').filter(Boolean).pop() || trimmed
  const lower = bare
    .replace(/\[[^\]]*\]$/, '')
    .trim()
    .toLowerCase()
  if (!lower) return ''
  if (Object.prototype.hasOwnProperty.call(BARE_CLAUDE_ALIASES, lower)) {
    return BARE_CLAUDE_ALIASES[lower]
  }
  if (lower.startsWith('claude-')) {
    return lower.replace(/(\d+)\.(\d+)/g, '$1-$2')
  }
  return lower
}

export function parseClaudeModelIdentity(
  raw: string
): { family: string; major: number; minor: number; canonical: string } | null {
  const canonical = canonicalizePoolModelId(raw)
  if (!canonical.startsWith('claude-')) return null
  const tokens = canonical.slice('claude-'.length).split('-').filter(Boolean)
  if (tokens.length < 2) return null
  const isShortDigits = (t: string) => /^\d{1,2}$/.test(t)
  const isAlpha = (t: string) => /^[a-z]+$/.test(t)

  if (isAlpha(tokens[0]) && isShortDigits(tokens[1])) {
    const minor = tokens[2] && isShortDigits(tokens[2]) ? Number(tokens[2]) : 0
    return { family: tokens[0], major: Number(tokens[1]), minor, canonical }
  }
  if (isShortDigits(tokens[0])) {
    const major = Number(tokens[0])
    if (isShortDigits(tokens[1]) && tokens[2] && isAlpha(tokens[2])) {
      return { family: tokens[2], major, minor: Number(tokens[1]), canonical }
    }
    if (isAlpha(tokens[1])) {
      return { family: tokens[1], major, minor: 0, canonical }
    }
  }
  return null
}

export function classifyAnthropicModelTier(
  raw: string
): 'new' | 'legacy' | null {
  const parsed = parseClaudeModelIdentity(raw)
  if (!parsed) return null
  if (parsed.major > 5 || (parsed.major === 5 && parsed.minor >= 5)) {
    return 'new'
  }
  return 'legacy'
}

export function detectPoolModelPreset(
  allowedModels: readonly string[] | null | undefined
): PoolModelPreset {
  const list = normalizePoolAllowedModelsList(allowedModels)
  if (list.length === 0) return 'all'
  if (list.length === 1 && list[0] === POOL_MODEL_TOKEN_ANTHROPIC_NEW) {
    return 'anthropic_new'
  }
  if (list.length === 1 && list[0] === POOL_MODEL_TOKEN_ANTHROPIC_LEGACY) {
    return 'anthropic_legacy'
  }
  return 'custom'
}

export function poolModelsSummaryLabel(
  allowedModels: readonly string[] | null | undefined,
  { compact = false }: { compact?: boolean } = {}
): string {
  const list = normalizePoolAllowedModelsList(allowedModels)
  const preset = detectPoolModelPreset(list)
  if (preset === 'all') return '全部模型'
  if (preset === 'anthropic_new') {
    return compact ? '新模型 5-5+' : 'Anthropic 新模型 (5-5+)'
  }
  if (preset === 'anthropic_legacy') {
    return compact ? '旧模型 <5-5' : 'Anthropic 旧模型 (<5-5)'
  }
  return `指定 ${list.length} 个模型`
}

export function candidateMatchesProviderScope(
  candidate: { node_type: PoolNodeType; protocol?: string | null },
  scope: ProviderScope
): boolean {
  if (scope === 'mixed') return true
  if (scope === 'api') return candidate.node_type === 'api_endpoint'
  const proto = String(candidate.protocol || '')
    .trim()
    .toLowerCase()
  if (scope === 'anthropic') {
    return (
      candidate.node_type === 'claude_vm' ||
      (candidate.node_type === 'api_endpoint' &&
        (proto === 'anthropic' || proto === 'claude'))
    )
  }
  if (scope === 'openai') {
    return (
      candidate.node_type === 'codex_vm' ||
      (candidate.node_type === 'api_endpoint' &&
        (proto === 'openai' || proto === 'codex'))
    )
  }
  if (scope === 'google') {
    return (
      candidate.node_type === 'gemini_env' ||
      (candidate.node_type === 'api_endpoint' &&
        (proto === 'google' || proto === 'gemini'))
    )
  }
  return true
}

export function shouldResetPoolDraft({
  dirty,
  syncedPoolId,
  nextPoolId,
}: {
  dirty: boolean
  syncedPoolId: string
  nextPoolId: string
}): boolean {
  return !(dirty && syncedPoolId === nextPoolId)
}
