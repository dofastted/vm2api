export type ModelPlatform = 'anthropic' | 'openai' | 'google'
export type CatalogTab = ModelPlatform | 'api'
export type Pass1mMode = 'true' | 'false' | 'inherit'
export type BetaFilter = 'all' | 'pass' | 'strip' | 'inherit'
export type CatalogMode =
  'worker_intersect_policy' | 'worker_only' | 'policy_only'

export const DEFAULT_GEMINI_EFFORT = 'medium' as const
export const GEMINI_EFFORT_ORDER = [
  'minimal',
  'low',
  'medium',
  'high',
  'xhigh',
] as const

export type ThinkingCapabilities = {
  supported?: boolean
  types?: {
    adaptive?: { supported?: boolean }
    enabled?: { supported?: boolean }
  }
}

export type EffortCapabilities = {
  supported?: boolean
  minimal?: { supported?: boolean }
  low?: { supported?: boolean }
  medium?: { supported?: boolean }
  high?: { supported?: boolean }
  xhigh?: { supported?: boolean }
  max?: { supported?: boolean }
}

export type ModelCaps = {
  context_window?: number
  supports_1m?: boolean
  supports_adaptive?: boolean
  supports_effort?: boolean
  supports_thinking?: boolean
  thinking_mode?: string
  requires_adaptive?: boolean
  supported_efforts?: string[]
  min_effort?: string
  thinking?: ThinkingCapabilities
  effort?: EffortCapabilities
}

export type ModelEffort =
  '' | 'off' | 'minimal' | 'low' | 'medium' | 'high' | 'xhigh' | 'max'

export type ModelParams = {
  on_adaptive?: string
  on_enabled?: string
  thinking_fallback_budget?: number
  max_tokens_default?: number
  default_max_tokens?: number
  max_tokens_cap?: number
  default_effort?: ModelEffort
  default_effort_pinned?: boolean
}

export type ModelBetas = {
  required?: string[]
  drop?: string[]
  allow_client?: boolean
  pass_context_1m?: boolean
}

/** Upstream Codex catalog facts saved by “同步 GPT”; absent until a sync carries them. */
export type CatalogMeta = {
  description?: string
  priority?: number
  visibility?: string
  context_window?: number
  max_context_window?: number
  default_reasoning_level?: string
  supported_reasoning_levels?: string[]
  service_tiers?: { id: string; name: string; description?: string }[]
  input_modalities?: string[]
  supports_search_tool?: boolean
  supports_parallel_tool_calls?: boolean
  supported_in_api?: boolean
  synced_at?: string
}

export type ModelEntry = {
  id: string
  enabled?: boolean
  display_name?: string
  family?: string
  sort?: number
  aliases?: string[]
  capabilities?: ModelCaps
  params?: ModelParams
  betas?: ModelBetas
  catalog?: CatalogMeta
  expose_fast?: boolean
}

export type ImageToolModel = {
  id: string
  display_name: string
  snapshots: string[]
  upstream_default: boolean
  sort: number
  enabled: boolean
}

export type PolicyDefaults = {
  strip_context_1m?: boolean
  normalize_thinking?: boolean
  thinking_fallback_budget?: number
  max_tokens?: number
  context_1m_whitelist?: string[]
}

export type ModelPolicy = {
  version?: number
  updated_at?: string
  source?: string
  catalog_mode?: string
  allow_third_party_models?: boolean
  defaults?: PolicyDefaults
  models?: Record<string, Omit<ModelEntry, 'id'>>
  aliases?: Record<string, string>
  image_tools?: Record<string, { enabled: boolean }>
}

export type PolicyPayload = {
  policy?: ModelPolicy
  presets?: ModelPolicy['models']
  models?: ModelEntry[]
  effective?: { id: string }[]
  image_tools?: ImageToolModel[]
  synced?: number
}

/** Extended pricing map entry carrying optional OAuth multiplier from billing-models. */
export type ExtendedPolicyPrice = {
  id: string
  source: import('@/types/panel-pricing').PriceSource
  effective: import('@/types/panel-pricing').Price
  oauth_multiplier?: number | null
}

/** API channel model row from `GET /api/panel/api-endpoints?view=models`. */
export type ApiModelPricing = {
  id: string
  platform: string
  source: import('@/types/panel-pricing').PriceSource
  effective: import('@/types/panel-pricing').Price
}

export type ApiModelViewEntry = {
  name: string
  alias?: string
  pricing?: ApiModelPricing | null
}

export type ApiChannelView = {
  id: string
  name?: string
  protocol?: string
  prefix?: string
  disabled?: boolean
  /** Returned by `?view=models`: enabled + at least one usable non-cooling key. */
  available?: boolean
  models?: ApiModelViewEntry[]
}

export type ApiChannelsViewPayload = {
  items?: ApiChannelView[]
}

export type FlattenedApiModel = {
  key: string
  channelId: string
  channelName: string
  protocol: string
  prefix: string
  channelDisabled: boolean
  available?: boolean
  name: string
  publicId: string
  alias: string
  pricing: ApiModelPricing | null
}

const API_PROTOCOL_LABELS: Record<string, string> = {
  anthropic: 'Anthropic',
  openai: 'OpenAI',
  gemini: 'Gemini',
}

export function protocolLabel(protocol: string | undefined): string {
  const key = String(protocol || '').toLowerCase()
  return API_PROTOCOL_LABELS[key] || protocol || '自定义'
}

export function flattenApiModels(
  items: ApiChannelView[] | undefined
): FlattenedApiModel[] {
  const out: FlattenedApiModel[] = []
  for (const ch of items || []) {
    const channelId = ch.id || ''
    const channelName = ch.name?.trim() || channelId || '未命名渠道'
    const protocol = String(ch.protocol || 'openai').toLowerCase()
    const prefix = String(ch.prefix || '').trim()
    const channelDisabled = Boolean(ch.disabled)
    const available =
      typeof ch.available === 'boolean' ? ch.available : undefined
    for (const m of ch.models || []) {
      const name = String(m.name || '').trim()
      if (!name) continue
      const alias = String(m.alias || '').trim()
      const publicId =
        prefix && !name.startsWith(prefix) ? `${prefix}${name}` : name
      out.push({
        key: `${channelId}::${name}`,
        channelId,
        channelName,
        protocol,
        prefix,
        channelDisabled,
        available,
        name,
        publicId,
        alias,
        pricing: m.pricing ?? null,
      })
    }
  }
  return out
}

/** Use backend `available` directly; do not infer availability when absent. */
export function apiModelStatus(row: FlattenedApiModel): {
  label: string
  live: boolean
  variant: 'default' | 'secondary' | 'outline'
} {
  if (row.channelDisabled) {
    return { label: '停用', live: false, variant: 'outline' }
  }
  if (row.available === true) {
    return { label: '对外', live: true, variant: 'default' }
  }
  if (row.available === false) {
    return { label: '不可用', live: false, variant: 'secondary' }
  }
  return { label: '未上报', live: false, variant: 'secondary' }
}

const DEFAULT_WHITELIST = ['claude-sonnet-5', 'claude-sonnet-5-*']

export function cloneJson<T>(value: T): T {
  return JSON.parse(JSON.stringify(value)) as T
}

export function emptyPolicy(): ModelPolicy {
  return {
    catalog_mode: 'worker_intersect_policy',
    defaults: {
      context_1m_whitelist: [...DEFAULT_WHITELIST],
    },
    models: {},
  }
}

export function hydratePolicy(raw: unknown): ModelPolicy {
  const pol =
    raw && typeof raw === 'object'
      ? cloneJson(raw as ModelPolicy)
      : emptyPolicy()
  pol.defaults = pol.defaults || {}
  if (!Array.isArray(pol.defaults.context_1m_whitelist)) {
    pol.defaults.context_1m_whitelist = [...DEFAULT_WHITELIST]
  }
  pol.models = pol.models || {}
  for (const rec of Object.values(pol.models)) {
    if (!rec || typeof rec !== 'object') continue
    rec.params = rec.params || {}
    rec.betas = rec.betas || {}
    // 不把未设置的 pass_context_1m 坍缩成 boolean。
  }
  if (!pol.catalog_mode) pol.catalog_mode = 'worker_intersect_policy'
  return pol
}

export function listModelEntries(pol: ModelPolicy): ModelEntry[] {
  return Object.entries(pol.models || {})
    .map(([id, rec]) => ({ id, ...rec }))
    .sort(
      (a, b) =>
        (a.sort ?? 100) - (b.sort ?? 100) ||
        String(a.id).localeCompare(String(b.id))
    )
}

export function context1mWhitelist(pol: ModelPolicy): string[] {
  const list = pol.defaults?.context_1m_whitelist
  return Array.isArray(list) && list.length ? list : [...DEFAULT_WHITELIST]
}

export function matchContext1mPattern(pattern: string, model: string): boolean {
  const p = pattern.trim().toLowerCase()
  if (!p) return false
  const parts = model.trim().split('/').filter(Boolean)
  const m = parts[parts.length - 1] || ''
  const bare = m.replace(/(\[1m\])+$/i, '').toLowerCase()
  if (p.endsWith('*')) return bare.startsWith(p.slice(0, -1))
  return bare === p
}

export function passContext1mMode(m: ModelEntry): Pass1mMode {
  const v = m.betas?.pass_context_1m
  if (v === true) return 'true'
  if (v === false) return 'false'
  return 'inherit'
}

export function fastAliasId(m: ModelEntry): string {
  return `${m.id}-fast`
}

export function hasPriorityTier(m: ModelEntry): boolean {
  return !!m.catalog?.service_tiers?.some((tier) => tier?.id === 'priority')
}

export function fastAliasState(m: ModelEntry): {
  alias: string
  enabled: boolean
  available: boolean
  reason: string
} {
  const alias = fastAliasId(m)
  if (/-fast$/i.test(m.id)) {
    return {
      alias,
      enabled: false,
      available: false,
      reason: '实际目录模型使用此 ID',
    }
  }
  if (!hasPriorityTier(m)) {
    return {
      alias,
      enabled: m.expose_fast === true,
      available: false,
      reason: '上游目录未声明 priority 档位',
    }
  }
  if (m.enabled === false) {
    return {
      alias,
      enabled: m.expose_fast === true,
      available: false,
      reason: '先启用基模型',
    }
  }
  return { alias, enabled: m.expose_fast === true, available: true, reason: '' }
}

export function passContext1mEffective(
  m: ModelEntry,
  pol: ModelPolicy
): boolean {
  if (typeof m.betas?.pass_context_1m === 'boolean')
    return m.betas.pass_context_1m
  return context1mWhitelist(pol).some((p) => matchContext1mPattern(p, m.id))
}

export function contextWindowLabel(m: ModelEntry): {
  text: string
  native1m: boolean
} {
  const caps = m.capabilities || {}
  const native1m = !!caps.supports_1m
  const win = Number(caps.context_window || 0)
  const text =
    win >= 1_000_000 || native1m ? '1M' : `${Math.floor(win / 1000)}K`
  return { text, native1m }
}

export function thinkingPolicyLabel(m: ModelEntry): string {
  const params = m.params || {}
  const caps = m.capabilities || {}
  const en = params.on_enabled || 'passthrough'
  const ad =
    params.on_adaptive ||
    (caps.supports_adaptive ? 'passthrough' : 'convert_to_enabled')
  if (en === 'convert_to_adaptive') return 'enabled→adaptive'
  if (ad === 'convert_to_enabled') return 'adaptive→enabled'
  if (en === 'strip' || ad === 'strip') return '剥离'
  return '透传'
}

export function filterModels(
  all: ModelEntry[],
  pol: ModelPolicy,
  q: string,
  family: string,
  beta: BetaFilter,
  onlyLive = false,
  effectiveIds?: Set<string>
): ModelEntry[] {
  const needle = q.trim().toLowerCase()
  return all.filter((m) => {
    if (onlyLive && effectiveIds && !effectiveIds.has(m.id)) return false
    if (family !== 'all' && String(m.family || '').toLowerCase() !== family) {
      return false
    }
    if (beta === 'pass' && !passContext1mEffective(m, pol)) return false
    if (beta === 'strip' && passContext1mEffective(m, pol)) return false
    if (beta === 'inherit' && passContext1mMode(m) !== 'inherit') return false
    if (!needle) return true
    const hay = [m.id, m.display_name, m.family, ...(m.aliases || [])]
      .join(' ')
      .toLowerCase()
    return hay.includes(needle)
  })
}

export function familyOptions(all: ModelEntry[]): string[] {
  const set = new Set<string>()
  for (const m of all) set.add(String(m.family || 'other').toLowerCase())
  return ['all', ...[...set].sort()]
}

export function policyStats(
  all: ModelEntry[],
  pol: ModelPolicy,
  effectiveIds: Set<string>
): { configured: number; enabled: number; live: number; pass1m: number } {
  return {
    configured: all.length,
    enabled: all.filter((m) => m.enabled !== false).length,
    live: effectiveIds.size,
    pass1m: all.filter((m) => passContext1mEffective(m, pol)).length,
  }
}

export function applyPassContext1m(
  rec: Omit<ModelEntry, 'id'>,
  mode: Pass1mMode
): void {
  rec.betas = rec.betas || {}
  if (mode === 'inherit') {
    delete rec.betas.pass_context_1m
    return
  }
  rec.betas.pass_context_1m = mode === 'true'
}

export function isCatalogMode(v: string | undefined): v is CatalogMode {
  return (
    v === 'worker_intersect_policy' ||
    v === 'worker_only' ||
    v === 'policy_only'
  )
}

function fmtTokens(n: number): string {
  if (n >= 1_000_000) return `${Number((n / 1_000_000).toFixed(2))}M`
  if (n >= 1000) return `${Math.round(n / 1000)}K`
  return String(n)
}

const MODALITY_LABEL: Record<string, string> = { text: '文本', image: '图像' }
const VISIBILITY_LABEL: Record<string, string> = {
  list: '列出',
  hide: '隐藏',
  none: '不列出',
}

function yesNo(v: boolean | undefined): string {
  if (v === undefined) return '—'
  return v ? '支持' : '不支持'
}

export type CatalogFacts = {
  synced: boolean
  context: string
  maxContext: string
  defaultEffort: string
  efforts: string
  tierNames: string
  tiers: string
  input: string
  search: string
  parallel: string
  visibility: string
  description: string
  syncedAt: string
}

/** OpenAI page facts from the synced catalog only; never from seed constants. */
export function catalogFacts(m: ModelEntry): CatalogFacts {
  const c = m.catalog
  if (!c) {
    const none = '未同步'
    return {
      synced: false,
      context: none,
      maxContext: none,
      defaultEffort: none,
      efforts: none,
      tierNames: none,
      tiers: none,
      input: none,
      search: none,
      parallel: none,
      visibility: none,
      description: '',
      syncedAt: '',
    }
  }
  const levels = c.supported_reasoning_levels || []
  const noTiers = c.service_tiers ? '无' : '—'
  return {
    synced: true,
    context: c.context_window ? fmtTokens(c.context_window) : '—',
    maxContext: c.max_context_window ? fmtTokens(c.max_context_window) : '—',
    defaultEffort: c.default_reasoning_level || '—',
    efforts: levels.length ? levels.join(' / ') : '—',
    tierNames: c.service_tiers?.length
      ? c.service_tiers.map((t) => t.name).join(' / ')
      : noTiers,
    tiers: c.service_tiers?.length
      ? c.service_tiers
          .map((t) => (t.name === t.id ? t.name : `${t.name}（${t.id}）`))
          .join(' / ')
      : noTiers,
    input: c.input_modalities?.length
      ? c.input_modalities.map((x) => MODALITY_LABEL[x] || x).join(' / ')
      : '—',
    search: yesNo(c.supports_search_tool),
    parallel: yesNo(c.supports_parallel_tool_calls),
    visibility: c.visibility
      ? VISIBILITY_LABEL[c.visibility] || c.visibility
      : '—',
    description: c.description || '',
    syncedAt: c.synced_at || '',
  }
}

const GEMINI_EFFORT_RANK = new Map<string, number>(
  GEMINI_EFFORT_ORDER.map((tier, idx) => [tier, idx])
)

function normalizeGeminiEffortToken(raw: string | undefined | null): string {
  const s = String(raw || '')
    .trim()
    .toLowerCase()
  if (s === 'max' || s === 'extra-high' || s === 'extra_high') return 'xhigh'
  return GEMINI_EFFORT_RANK.has(s) ? s : ''
}

export function sortGeminiEfforts(tiers: readonly string[]): string[] {
  const seen = new Set<string>()
  for (const item of tiers) {
    const norm = normalizeGeminiEffortToken(item)
    if (norm) seen.add(norm)
  }
  return [...seen].sort(
    (a, b) =>
      (GEMINI_EFFORT_RANK.get(a) ?? 99) - (GEMINI_EFFORT_RANK.get(b) ?? 99)
  )
}

export function geminiSupportsEffort(m: ModelEntry): boolean {
  const caps = m.capabilities || {}
  if (
    caps.supports_thinking === false ||
    caps.supports_effort === false ||
    caps.thinking_mode === 'none' ||
    caps.thinking?.supported === false ||
    caps.effort?.supported === false
  ) {
    return false
  }
  if (Array.isArray(caps.supported_efforts)) {
    return sortGeminiEfforts(caps.supported_efforts).length > 0
  }
  if (caps.effort && typeof caps.effort.supported === 'boolean') {
    return caps.effort.supported
  }
  return true
}

export function geminiSupportedEfforts(m: ModelEntry): string[] {
  if (!geminiSupportsEffort(m)) return []
  const caps = m.capabilities || {}
  if (Array.isArray(caps.supported_efforts)) {
    return sortGeminiEfforts(caps.supported_efforts)
  }
  if (caps.effort?.supported === true) {
    const fromMap: string[] = []
    for (const tier of GEMINI_EFFORT_ORDER) {
      if (caps.effort[tier]?.supported === true) fromMap.push(tier)
    }
    if (caps.effort.max?.supported === true && !fromMap.includes('xhigh')) {
      fromMap.push('xhigh')
    }
    if (fromMap.length) return sortGeminiEfforts(fromMap)
  }
  const fallback = ['low', 'medium', 'high']
  const minEff = normalizeGeminiEffortToken(caps.min_effort)
  const defEff = normalizeGeminiEffortToken(m.params?.default_effort)
  if (minEff) fallback.push(minEff)
  if (defEff) fallback.push(defEff)
  return sortGeminiEfforts(fallback)
}

export function preferredGeminiDefaultEffort(efforts: string[]): string {
  const tiers = sortGeminiEfforts(efforts)
  if (tiers.includes('medium')) return 'medium'
  return tiers[0] || DEFAULT_GEMINI_EFFORT
}

export function geminiDefaultEffort(m: ModelEntry): string {
  if (!geminiSupportsEffort(m)) return 'off'
  const raw = String(m.params?.default_effort || '')
    .trim()
    .toLowerCase()
  if (raw === 'off') return 'off'
  const norm = normalizeGeminiEffortToken(raw)
  if (norm) return norm
  return preferredGeminiDefaultEffort(geminiSupportedEfforts(m))
}
