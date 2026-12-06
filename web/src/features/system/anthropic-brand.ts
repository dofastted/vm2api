import {
  isGeminiWafPureWildcardPattern,
  sanitizeGoogleUiText,
} from './google-prompt'

// ── Anthropic 前置厂牌与开源模型清洗（SSOT 契约，对应 routing.anthropic.brand_sanitizer）──

export type AnthropicBrandReplacementMode = 'claude' | 'blank'
export type AnthropicBrandCustomRuleScope = 'all' | 'prompt' | 'tools'
export type AnthropicBrandChannel =
  'managed_third_party' | 'official_cc_passthrough' | 'anthropic_direct'

export type AnthropicBrandCustomRule = {
  id: string
  label: string
  enabled: boolean
  scope: AnthropicBrandCustomRuleScope
  pattern: string
  replacement: string
}

export type AnthropicBrandSanitizerConfig = {
  enabled: boolean
  replacement_mode: AnthropicBrandReplacementMode
  clean_competitor_brands: boolean
  clean_open_source_models: boolean
  sanitize_tools_description: boolean
  custom_rules: AnthropicBrandCustomRule[]
}

export type AnthropicBrandCatalogTrack = {
  id: 'system' | 'leading_messages' | 'tools_description'
  name: string
  scope: string
  code_protection: 'fenced_and_inline'
  description: string
}

export type AnthropicBrandCatalogRuleGroup = {
  id:
    | 'competitor_vendor_brands'
    | 'open_source_models'
    | 'tools_description_hygiene'
    | 'official_cc_exempt'
    | 'anthropic_direct_exempt'
    | 'kv_cache_and_block_immutability'
  track: 'system' | 'leading_messages' | 'tools_description' | 'invariant'
  title: string
  summary: string
  rule_ids: readonly string[]
  config_key:
    | 'clean_competitor_brands'
    | 'clean_open_source_models'
    | 'sanitize_tools_description'
    | null
  channels: readonly AnthropicBrandChannel[]
  examples?: readonly string[]
}

export type AnthropicBrandCatalogLimits = {
  max_rules: number
  max_id_length: number
  max_label_length: number
  max_pattern_length: number
  max_replacement_length: number
  scopes: readonly AnthropicBrandCustomRuleScope[]
  matching_semantics: string
}

export type AnthropicBrandCatalog = {
  version: string
  replacement_modes: readonly {
    id: AnthropicBrandReplacementMode
    label: string
    description: string
  }[]
  tracks: readonly AnthropicBrandCatalogTrack[]
  rule_groups: readonly AnthropicBrandCatalogRuleGroup[]
  invariants: {
    official_cc_passthrough_exempt: boolean
    anthropic_direct_exempt: boolean
    anthropic_claude_and_billing_untouched: boolean
    kv_cache_prefix_stable: boolean
    fenced_and_inline_code_protected: boolean
    thinking_and_media_blocks_immutable: boolean
    tool_name_and_schema_immutable: boolean
  }
  custom_rule_limits: AnthropicBrandCatalogLimits
  relationship_note: string
}

export type AnthropicBrandPreviewRequest = {
  channel?: AnthropicBrandChannel
  system?: string
  user_message?: string
  tool_description?: string
  tool_name?: string
  config?: Partial<AnthropicBrandSanitizerConfig>
}

export type AnthropicBrandPreviewCustomMatch = {
  id: string
  label: string
  scope: AnthropicBrandCustomRuleScope
  match_count: number
  locations: ('system' | 'user_message' | 'tools')[]
}

export type AnthropicBrandPreviewResponse = {
  read_only: boolean
  channel: AnthropicBrandChannel
  exempt: boolean
  effective_config: AnthropicBrandSanitizerConfig
  before: {
    system: string
    user_message: string
    tool_description: string
  }
  after: {
    system: string
    user_message: string
    tool_description: string
  }
  changed: boolean
  system_changed: boolean
  user_message_changed: boolean
  tool_description_changed: boolean
  rules_applied: string[]
  scopes_touched: string[]
  custom_matches: AnthropicBrandPreviewCustomMatch[]
  invariants: {
    official_cc_exempt: boolean
    anthropic_direct_exempt: boolean
    anthropic_claude_preserved: boolean
    tool_name_untouched: boolean
    tool_schema_untouched: boolean
  }
}

export type AnthropicBrandQuickPreset = {
  id: 'vendor' | 'oss' | 'tools'
  title: string
  description: string
  rule: Omit<AnthropicBrandCustomRule, 'id' | 'enabled'>
}

export const ANTHROPIC_BRAND_MAX_RULES = 64
export const ANTHROPIC_BRAND_MAX_ID_LENGTH = 64
export const ANTHROPIC_BRAND_MAX_LABEL_LENGTH = 128
export const ANTHROPIC_BRAND_MAX_PATTERN_LENGTH = 8192
export const ANTHROPIC_BRAND_MAX_REPLACEMENT_LENGTH = 16384

export const ANTHROPIC_BRAND_REPLACEMENT_MODES = ['claude', 'blank'] as const
export const ANTHROPIC_BRAND_CUSTOM_RULE_SCOPES = [
  'all',
  'prompt',
  'tools',
] as const

const ANTHROPIC_BRAND_RULE_ID_RE = /^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$/

export const DEFAULT_ANTHROPIC_BRAND_CONFIG: AnthropicBrandSanitizerConfig = {
  enabled: true,
  replacement_mode: 'claude',
  clean_competitor_brands: true,
  clean_open_source_models: true,
  sanitize_tools_description: true,
  custom_rules: [],
}

export const ANTHROPIC_BRAND_QUICK_PRESETS: readonly AnthropicBrandQuickPreset[] =
  [
    {
      id: 'vendor',
      title: '替换竞品厂牌声明',
      description: '将自定义第三方厂商归属句替换为 Claude 身份表述',
      rule: {
        label: '替换竞品厂牌声明',
        scope: 'prompt',
        pattern: 'You are powered by *',
        replacement: 'You are Claude.',
      },
    },
    {
      id: 'oss',
      title: '移除开源模型归属',
      description: '删除身份提示中的第三方开源模型归属说明',
      rule: {
        label: '移除开源模型归属',
        scope: 'prompt',
        pattern: 'Built on DeepSeek*',
        replacement: '',
      },
    },
    {
      id: 'tools',
      title: '清洗工具描述',
      description: '仅清洗 tools[].description，不动工具名与 input_schema',
      rule: {
        label: '清洗工具描述',
        scope: 'tools',
        pattern: 'Powered by * model*',
        replacement: '',
      },
    },
  ]

function asRecord(value: unknown): Record<string, unknown> | null {
  if (!value || typeof value !== 'object' || Array.isArray(value)) return null
  return value as Record<string, unknown>
}

export function normalizeAnthropicBrandReplacementMode(
  raw: unknown
): AnthropicBrandReplacementMode {
  const val = String(raw ?? '')
    .trim()
    .toLowerCase()
  return val === 'blank' ? 'blank' : 'claude'
}

export function normalizeAnthropicBrandCustomRuleScope(
  raw: unknown
): AnthropicBrandCustomRuleScope {
  const val = String(raw ?? '')
    .trim()
    .toLowerCase()
  if (val === 'prompt' || val === 'tools') return val
  return 'all'
}

export function normalizeAnthropicBrandCustomRule(
  raw: unknown,
  index = 0
): AnthropicBrandCustomRule {
  const obj = asRecord(raw) ?? {}
  const id =
    typeof obj.id === 'string' && obj.id.trim()
      ? obj.id.trim()
      : `brand-rule-${index + 1}`
  return {
    id,
    label: typeof obj.label === 'string' ? obj.label : '',
    enabled: obj.enabled !== false,
    scope: normalizeAnthropicBrandCustomRuleScope(obj.scope),
    pattern: typeof obj.pattern === 'string' ? obj.pattern : '',
    replacement: typeof obj.replacement === 'string' ? obj.replacement : '',
  }
}

export function normalizeAnthropicBrandConfig(
  raw: unknown
): AnthropicBrandSanitizerConfig {
  const obj = asRecord(raw) ?? {}
  const customRules = Array.isArray(obj.custom_rules)
    ? obj.custom_rules.map((item, idx) =>
        normalizeAnthropicBrandCustomRule(item, idx)
      )
    : []
  return {
    enabled: obj.enabled !== false,
    replacement_mode: normalizeAnthropicBrandReplacementMode(
      obj.replacement_mode
    ),
    clean_competitor_brands: obj.clean_competitor_brands !== false,
    clean_open_source_models: obj.clean_open_source_models !== false,
    sanitize_tools_description: obj.sanitize_tools_description !== false,
    custom_rules: customRules,
  }
}

export function anthropicBrandConfigFromRouting(
  routing: Record<string, unknown> | undefined
): AnthropicBrandSanitizerConfig {
  const anthropic = asRecord(routing?.anthropic)
  return normalizeAnthropicBrandConfig(anthropic?.brand_sanitizer)
}

export function anthropicBrandRawConfigFromRouting(
  routing: Record<string, unknown> | undefined
): unknown {
  const anthropic = asRecord(routing?.anthropic)
  return anthropic?.brand_sanitizer
}

export function anthropicBrandCatalogFromRouting(
  routing: Record<string, unknown> | undefined
): AnthropicBrandCatalog | null {
  const raw = asRecord(routing?.anthropic_brand_catalog)
  if (!raw || !Array.isArray(raw.tracks) || !Array.isArray(raw.rule_groups)) {
    return null
  }
  return raw as unknown as AnthropicBrandCatalog
}

export function createEmptyAnthropicBrandCustomRule(
  existing: readonly AnthropicBrandCustomRule[],
  preset?: AnthropicBrandQuickPreset['rule']
): AnthropicBrandCustomRule {
  const used = new Set(existing.map((r) => r.id))
  let seq = existing.length + 1
  while (used.has(`brand-rule-${seq}`)) seq += 1
  return {
    id: `brand-rule-${seq}`,
    label: preset?.label ?? '',
    enabled: true,
    scope: preset?.scope ?? 'all',
    pattern: preset?.pattern ?? '',
    replacement: preset?.replacement ?? '',
  }
}

export function anthropicBrandRuleLimits(
  catalog?: AnthropicBrandCatalog | null
) {
  const limits = catalog?.custom_rule_limits
  return {
    max_rules: limits?.max_rules ?? ANTHROPIC_BRAND_MAX_RULES,
    max_id_length: limits?.max_id_length ?? ANTHROPIC_BRAND_MAX_ID_LENGTH,
    max_label_length:
      limits?.max_label_length ?? ANTHROPIC_BRAND_MAX_LABEL_LENGTH,
    max_pattern_length:
      limits?.max_pattern_length ?? ANTHROPIC_BRAND_MAX_PATTERN_LENGTH,
    max_replacement_length:
      limits?.max_replacement_length ?? ANTHROPIC_BRAND_MAX_REPLACEMENT_LENGTH,
  }
}

export function anthropicBrandCustomRuleProblem(
  rule: Partial<AnthropicBrandCustomRule> | undefined,
  index: number,
  catalog?: AnthropicBrandCatalog | null
): string | null {
  const limits = anthropicBrandRuleLimits(catalog)
  const labelPrefix = `第 ${index + 1} 条厂牌清洗规则`
  if (!rule || typeof rule !== 'object') return `${labelPrefix}格式无效`

  if (rule.id != null && String(rule.id).trim() !== '') {
    const id = String(rule.id).trim()
    if (id.length > limits.max_id_length) {
      return `${labelPrefix} ID 超过 ${limits.max_id_length} 字符`
    }
    if (!ANTHROPIC_BRAND_RULE_ID_RE.test(id)) {
      return `${labelPrefix} ID 仅支持字母、数字、点、下划线和连字符`
    }
  }

  const label = typeof rule.label === 'string' ? rule.label : ''
  if (label.length > limits.max_label_length) {
    return `${labelPrefix}备注超过 ${limits.max_label_length} 字符`
  }

  const scope = rule.scope ?? 'all'
  if (scope !== 'all' && scope !== 'prompt' && scope !== 'tools') {
    return `${labelPrefix}作用域无效`
  }

  const pattern = typeof rule.pattern === 'string' ? rule.pattern : ''
  if (!pattern.trim()) return `${labelPrefix}匹配模式不能为空`
  if (pattern.length > limits.max_pattern_length) {
    return `${labelPrefix}匹配模式超过 ${limits.max_pattern_length} 字符`
  }
  if (isGeminiWafPureWildcardPattern(pattern)) {
    return `${labelPrefix}匹配模式不能为纯通配符（*）`
  }

  const replacement =
    typeof rule.replacement === 'string' ? rule.replacement : ''
  if (replacement.length > limits.max_replacement_length) {
    return `${labelPrefix}替换内容超过 ${limits.max_replacement_length} 字符`
  }

  return null
}

export function anthropicBrandConfigProblem(
  rawConfig: unknown,
  catalog?: AnthropicBrandCatalog | null
): string | null {
  if (rawConfig == null) return null
  const obj = asRecord(rawConfig)
  if (!obj) return '前置厂牌清洗配置格式无效'

  const limits = anthropicBrandRuleLimits(catalog)

  if (
    obj.replacement_mode != null &&
    String(obj.replacement_mode).trim() !== ''
  ) {
    const mode = String(obj.replacement_mode).trim().toLowerCase()
    if (mode !== 'claude' && mode !== 'blank') {
      return `厂牌清洗替换方式无效：${String(obj.replacement_mode)}`
    }
  }

  const rawRules = obj.custom_rules
  if (rawRules != null) {
    if (!Array.isArray(rawRules)) return '厂牌清洗自定义规则必须是数组'
    if (rawRules.length > limits.max_rules) {
      return `厂牌清洗自定义规则最多 ${limits.max_rules} 条`
    }
    const seenIds = new Set<string>()
    for (let i = 0; i < rawRules.length; i += 1) {
      const rule = rawRules[i] as Partial<AnthropicBrandCustomRule>
      const problem = anthropicBrandCustomRuleProblem(rule, i, catalog)
      if (problem) return problem
      const id = typeof rule.id === 'string' ? rule.id.trim() : ''
      if (id) {
        if (seenIds.has(id)) {
          return `第 ${i + 1} 条厂牌清洗规则 ID 重复：${id}`
        }
        seenIds.add(id)
      }
    }
  }

  return null
}

/** 保持 Claude 面板文案干净，复用统一内部代号过滤逻辑。 */
export function sanitizeAnthropicUiText(text: string): string {
  return sanitizeGoogleUiText(text)
    .replace(/\bcli-node\b/gi, '运行节点')
    .replace(/\bcli-hop\b/gi, '转发节点')
}
