import type { CragGeminiUsageMaskPresets } from '@/types/panel-routing'
import { PREVIEW_CALLER_SYSTEM } from '@/lib/persona-template'

export const GOOGLE_PREVIEW_CALLER_SYSTEM = PREVIEW_CALLER_SYSTEM.replace(
  '‹调用方 system›',
  '‹调用方系统提示词›'
)

type Compat = Record<string, unknown>
export const CRAGGEMINI_PERSONA_PRESETS = ['official_full', 'zero'] as const
export type CragGeminiPersona = (typeof CRAGGEMINI_PERSONA_PRESETS)[number]
export const GOOGLE_USAGE_MASK_FIELD = 'craggemini_usage_passthrough_presets'

export function cragGeminiUsageMaskEnabled(
  compat: Compat | undefined,
  preset: CragGeminiPersona
): boolean {
  return asRecord(compat?.[GOOGLE_USAGE_MASK_FIELD])?.[preset] === true
}

export function setCragGeminiUsageMask(
  compat: Compat,
  preset: CragGeminiPersona,
  enabled: boolean,
  server?: Compat
): Compat {
  const next = { ...compat }
  const flags: CragGeminiUsageMaskPresets = {
    ...asRecord(compat[GOOGLE_USAGE_MASK_FIELD]),
  }
  if (
    !enabled &&
    asRecord(server?.[GOOGLE_USAGE_MASK_FIELD])?.[preset] === undefined
  ) {
    delete flags[preset]
  } else {
    flags[preset] = enabled
  }
  if (Object.keys(flags).length || server?.[GOOGLE_USAGE_MASK_FIELD]) {
    next[GOOGLE_USAGE_MASK_FIELD] = flags
  } else {
    delete next[GOOGLE_USAGE_MASK_FIELD]
  }
  return next
}

export type CragGeminiInboundSystemMode =
  'default' | 'strict_pure' | 'keyword_replace'
export type CragGeminiSystemPlacement = 'system_prompt_append' | 'contents'
export type CragGeminiRuleMatchType = 'literal' | 'regex'
export type CragGeminiRuleAction = 'remove' | 'replace'

export type CragGeminiSystemPromptRule = {
  id: string
  enabled: boolean
  match_type: CragGeminiRuleMatchType
  pattern: string
  action: CragGeminiRuleAction
  replacement: string
  case_sensitive: boolean
}

export const CRAGGEMINI_SYSTEM_PROMPT_MAX = 32_768
export const CRAGGEMINI_INBOUND_SYSTEM_MODES = [
  'default',
  'strict_pure',
  'keyword_replace',
] as const
export const CRAGGEMINI_SYSTEM_PLACEMENTS = [
  'contents',
  'system_prompt_append',
] as const
/**
 * SSOT mirror of `routing.compatibility.craggemini_system_prompt_tag`
 * (`src/lib/gemini/inbound-system-policy.mjs`, Rust `gateway-sanitize::gemini_waf`): the XML tag
 * wrapping caller system directives relocated into `contents[]`.
 */
export const CRAGGEMINI_SYSTEM_PROMPT_TAG_DEFAULT = 'system_prompt'
/** Safe XML identifier: ASCII letter first, then letters/digits/underscore/hyphen, <= 64 chars. */
export const CRAGGEMINI_SYSTEM_PROMPT_TAG_RE = /^[a-zA-Z][a-zA-Z0-9_-]{0,63}$/
/** Host-reserved tags that may NOT be reused as the wrapper tag (case-insensitive). */
export const CRAGGEMINI_SYSTEM_PROMPT_TAG_RESERVED = [
  'identity',
  'USER_REQUEST',
  'user_rules',
  'user_information',
  'ADDITIONAL_METADATA',
  'antigravity',
  'agy_internal',
  'system_prompt_boundary',
  'skills',
  'artifacts',
  'guidelines',
  'work_efficiently',
  'communication_style',
  'slash_commands',
  'messaging',
  'subagents',
  'terminal_sandbox',
  'conversation_transcript',
  'mcp_servers',
  'workflows',
  'cli_overrides',
] as const

/**
 * SSOT mirror of `routing.compatibility.craggemini_custom_agent_profile`
 * (`src/lib/gemini/inbound-system-policy.mjs`, Rust `gateway-sanitize::gemini_waf`,
 * `test/fixtures/gemini-custom-agent-profile-golden.json`): the custom agent name used in
 * zero-inject mode (`craggemini_persona_preset = zero`).
 */
export const CRAGGEMINI_CUSTOM_AGENT_PROFILE_DEFAULT = 'coding-agent'
export const CRAGGEMINI_CUSTOM_AGENT_PROFILE_RE = /^[a-z0-9][a-z0-9_-]{0,63}$/
export const CRAGGEMINI_CUSTOM_AGENT_PROFILE_RESERVED = [
  'all',
  'default',
  'coordinator',
  'zero',
  'general',
  'software',
  'terminal',
  'shell',
  'coding',
] as const
export const CRAGGEMINI_CUSTOM_AGENT_PROFILE_FORBIDDEN_TOKENS = [
  'crag',
  'claude',
  'anthropic',
  'codex',
  'openai',
  'chatgpt',
  'gpt-',
  'gpt4',
  'gpt5',
  'cursor',
  'cline',
  'windsurf',
  'copilot',
  'aider',
  'deepseek',
  'kimi',
  'qwen',
  'minimax',
  'grok',
  'mistral',
  'llama',
  'workbuddy',
  'opencode',
  'openclaw',
  'roocode',
  'kilocode',
] as const

export type CragGeminiCustomAgentProfileProblemCode =
  'format' | 'reserved' | 'brand'

export const CRAGGEMINI_RULE_MAX_COUNT = 64
export const CRAGGEMINI_RULE_ID_MAX = 64
export const CRAGGEMINI_RULE_PATTERN_MAX = 512
export const CRAGGEMINI_RULE_REPLACEMENT_MAX = 2048

const NESTED_QUANTIFIER_RE =
  /\((?:[^()\\]|\\.)*[+*?]\s*\)(?:[+*?]|\{\d+,?\d*\})|\((?:[^()\\]|\\.)*\{[\d,]+\}\s*\)(?:[+*?]|\{\d+,?\d*\})/
const BACKREF_RE = /\\[1-9]/
const LOOKBEHIND_RE = /\(\?<[=!]/

export function cragGeminiPersonaFromCompat(
  compat: Compat | undefined
): CragGeminiPersona {
  const raw = String(
    compat?.craggemini_persona_preset ??
      compat?.persona_preset ??
      compat?.preset ??
      ''
  )
    .trim()
    .toLowerCase()
    .replace(/_/g, '-')
  return raw === 'zero' ||
    raw === '0' ||
    raw === 'replace' ||
    raw === '0-inject' ||
    raw === '0inject' ||
    raw === 'zero-inject'
    ? 'zero'
    : 'official_full'
}

export function setCragGeminiPersona(
  compat: Compat,
  preset: CragGeminiPersona,
  server?: Compat
): Compat {
  const next = { ...compat }
  // Undo restores the original spelling or absence, even on legacy inherited configurations.
  if (server && preset === cragGeminiPersonaFromCompat(server)) {
    if ('craggemini_persona_preset' in server) {
      next.craggemini_persona_preset = server.craggemini_persona_preset
      return next
    }
    delete next.craggemini_persona_preset
    if (cragGeminiPersonaFromCompat(next) === preset) return next
  }
  next.craggemini_persona_preset = preset
  return next
}

export function cragGeminiGlobalPromptFromCompat(
  compat: Compat | undefined
): string {
  return typeof compat?.craggemini_system_prompt === 'string'
    ? compat.craggemini_system_prompt
    : ''
}

export function cragGeminiInboundModeFromCompat(
  compat: Compat | undefined
): CragGeminiInboundSystemMode {
  const raw = String(compat?.craggemini_inbound_system_mode ?? '')
    .trim()
    .toLowerCase()
  if (raw === 'strict_pure' || raw === 'keyword_replace') return raw
  return 'default'
}

export function cragGeminiSystemPlacementFromCompat(
  compat: Compat | undefined
): CragGeminiSystemPlacement {
  const raw = String(compat?.craggemini_system_placement ?? '')
    .trim()
    .toLowerCase()
  if (
    raw === 'system_prompt_append' ||
    raw === 'system' ||
    raw === 'append' ||
    raw === 'system_instruction'
  ) {
    return 'system_prompt_append'
  }
  return 'contents'
}

/**
 * Strips whitespace plus one matched `<`/`>` pair so the panel accepts either `system_prompt` or
 * `<system_prompt>`. Returns the bare candidate (not validated).
 */
export function canonicalizeCragGeminiSystemPromptTagInput(
  value: unknown
): string {
  let raw = typeof value === 'string' ? value.trim() : ''
  if (raw.length >= 3 && raw.startsWith('<') && raw.endsWith('>')) {
    raw = raw.slice(1, -1).trim()
  }
  return raw
}

/** True when `tag` collides with a host-reserved envelope name (case-insensitive). */
export function isReservedCragGeminiSystemPromptTag(tag: string): boolean {
  const lower = tag.toLowerCase()
  return CRAGGEMINI_SYSTEM_PROMPT_TAG_RESERVED.some(
    (reserved) => reserved.toLowerCase() === lower
  )
}

/**
 * Read-path normalizer: fails SAFE back to `system_prompt` for missing/invalid/reserved values, so
 * a bad stored config can never drop the wrapper or emit a host-reserved envelope.
 */
export function cragGeminiSystemPromptTagFromCompat(
  compat: Compat | undefined
): string {
  const candidate = canonicalizeCragGeminiSystemPromptTagInput(
    compat?.craggemini_system_prompt_tag
  )
  if (!candidate) return CRAGGEMINI_SYSTEM_PROMPT_TAG_DEFAULT
  if (!CRAGGEMINI_SYSTEM_PROMPT_TAG_RE.test(candidate)) {
    return CRAGGEMINI_SYSTEM_PROMPT_TAG_DEFAULT
  }
  if (isReservedCragGeminiSystemPromptTag(candidate)) {
    return CRAGGEMINI_SYSTEM_PROMPT_TAG_DEFAULT
  }
  return candidate
}

/**
 * Returns `null` when `value` is a usable custom agent name, otherwise a short machine reason:
 * `format` | `reserved` | `brand`. Matches `test/fixtures/gemini-custom-agent-profile-golden.json`.
 */
export function cragGeminiCustomAgentProfileProblem(
  value: unknown
): CragGeminiCustomAgentProfileProblemCode | null {
  const slug = typeof value === 'string' ? value.trim() : ''
  if (!CRAGGEMINI_CUSTOM_AGENT_PROFILE_RE.test(slug)) return 'format'
  if (
    (CRAGGEMINI_CUSTOM_AGENT_PROFILE_RESERVED as readonly string[]).includes(
      slug
    ) ||
    slug.startsWith('coordinator-')
  ) {
    return 'reserved'
  }
  if (
    CRAGGEMINI_CUSTOM_AGENT_PROFILE_FORBIDDEN_TOKENS.some((tok) =>
      slug.includes(tok)
    )
  ) {
    return 'brand'
  }
  return null
}

/**
 * Save/inline validation message for `routing.compatibility.craggemini_custom_agent_profile`.
 * Blank / unset values return `null` because clearing restores the default `coding-agent`.
 */
export function cragGeminiCustomAgentProfileProblemMessage(
  value: unknown
): string | null {
  if (value == null) return null
  if (typeof value !== 'string') {
    return '自定义 Agent 名称必须是文本'
  }
  const slug = value.trim()
  if (!slug) return null
  const reason = cragGeminiCustomAgentProfileProblem(slug)
  if (reason === 'format') {
    return '名称需以小写字母或数字开头，仅支持小写字母、数字、下划线或连字符，最长 64 字符'
  }
  if (reason === 'reserved') {
    return '该名称为系统保留名称，请换一个名称'
  }
  if (reason === 'brand') {
    return '名称不能包含第三方品牌或工具名，请换一个名称'
  }
  return null
}

/** Read-path normalizer: empty / invalid / reserved / brand-tainted values fall back to `coding-agent`. */
export function normalizeCragGeminiCustomAgentProfile(value: unknown): string {
  if (cragGeminiCustomAgentProfileProblem(value) !== null) {
    return CRAGGEMINI_CUSTOM_AGENT_PROFILE_DEFAULT
  }
  return (value as string).trim()
}

export function cragGeminiCustomAgentProfileFromCompat(
  compat: Compat | undefined
): string {
  return normalizeCragGeminiCustomAgentProfile(
    compat?.craggemini_custom_agent_profile
  )
}

export function normalizeCragGeminiRule(
  raw: unknown,
  index = 0
): CragGeminiSystemPromptRule {
  const obj =
    raw && typeof raw === 'object' && !Array.isArray(raw)
      ? (raw as Record<string, unknown>)
      : {}
  const id =
    typeof obj.id === 'string' && obj.id.trim()
      ? obj.id.trim()
      : `rule-${index + 1}`
  const match_type: CragGeminiRuleMatchType =
    obj.match_type === 'regex' ? 'regex' : 'literal'
  const action: CragGeminiRuleAction =
    obj.action === 'replace' ? 'replace' : 'remove'
  const pattern = typeof obj.pattern === 'string' ? obj.pattern : ''
  const replacement =
    action === 'remove'
      ? ''
      : typeof obj.replacement === 'string'
        ? obj.replacement
        : ''
  return {
    id,
    enabled: obj.enabled !== false,
    match_type,
    pattern,
    action,
    replacement,
    case_sensitive: obj.case_sensitive === true,
  }
}

export function cragGeminiSystemPromptRulesFromCompat(
  compat: Compat | undefined
): CragGeminiSystemPromptRule[] {
  const raw = compat?.craggemini_system_prompt_rules
  if (!Array.isArray(raw)) return []
  return raw.map((item, idx) => normalizeCragGeminiRule(item, idx))
}

export function createEmptyCragGeminiRule(
  existing: readonly CragGeminiSystemPromptRule[]
): CragGeminiSystemPromptRule {
  const used = new Set(existing.map((r) => r.id))
  let seq = existing.length + 1
  while (used.has(`rule-${seq}`)) seq += 1
  return {
    id: `rule-${seq}`,
    enabled: true,
    match_type: 'literal',
    pattern: '',
    action: 'remove',
    replacement: '',
    case_sensitive: false,
  }
}

export function validateCragGeminiRegex(pattern: string): string | null {
  if (
    NESTED_QUANTIFIER_RE.test(pattern) ||
    BACKREF_RE.test(pattern) ||
    LOOKBEHIND_RE.test(pattern)
  ) {
    return '正则表达式包含高风险回溯或不支持的语法'
  }
  try {
    new RegExp(pattern, 'g')
  } catch {
    return '正则表达式语法无效'
  }
  return null
}

export function cragGeminiRuleProblem(
  rule: Partial<CragGeminiSystemPromptRule> | undefined,
  index: number
): string | null {
  const label = `第 ${index + 1} 条规则`
  if (!rule || typeof rule !== 'object') return `${label}格式无效`
  const id = typeof rule.id === 'string' ? rule.id.trim() : ''
  if (!id) return `${label}缺少规则 ID`
  if (id.length > CRAGGEMINI_RULE_ID_MAX) {
    return `${label} ID 超过 ${CRAGGEMINI_RULE_ID_MAX} 字符`
  }
  const matchType = rule.match_type ?? 'literal'
  if (matchType !== 'literal' && matchType !== 'regex') {
    return `${label}匹配方式无效`
  }
  const action = rule.action ?? 'remove'
  if (action !== 'remove' && action !== 'replace') {
    return `${label}动作类型无效`
  }
  const pattern = typeof rule.pattern === 'string' ? rule.pattern : ''
  if (!pattern.trim()) return `${label}匹配内容不能为空`
  if (pattern.length > CRAGGEMINI_RULE_PATTERN_MAX) {
    return `${label}匹配内容超过 ${CRAGGEMINI_RULE_PATTERN_MAX} 字符`
  }
  if (matchType === 'regex') {
    const regexErr = validateCragGeminiRegex(pattern)
    if (regexErr) return `${label}${regexErr}`
  }
  const replacement =
    typeof rule.replacement === 'string' ? rule.replacement : ''
  if (replacement.length > CRAGGEMINI_RULE_REPLACEMENT_MAX) {
    return `${label}替换内容超过 ${CRAGGEMINI_RULE_REPLACEMENT_MAX} 字符`
  }
  return null
}

export function cragGeminiPromptProblem(
  compat: Compat | undefined
): string | null {
  if (
    cragGeminiGlobalPromptFromCompat(compat).length >
    CRAGGEMINI_SYSTEM_PROMPT_MAX
  ) {
    return `Google 全局系统提示词超过 ${CRAGGEMINI_SYSTEM_PROMPT_MAX} 字符`
  }
  if (cragGeminiPersonaFromCompat(compat) === 'zero') {
    const agentErr = cragGeminiCustomAgentProfileProblemMessage(
      compat?.craggemini_custom_agent_profile
    )
    if (agentErr) return `Google 自定义 Agent 名称无效：${agentErr}`
    return null
  }
  const rawMode = compat?.craggemini_inbound_system_mode
  if (rawMode != null && String(rawMode).trim() !== '') {
    const mode = String(rawMode).trim().toLowerCase()
    if (
      mode !== 'default' &&
      mode !== 'strict_pure' &&
      mode !== 'keyword_replace'
    ) {
      return `Google 调用方系统提示词处理无效：${rawMode}`
    }
  }
  const rawPlacement = compat?.craggemini_system_placement
  if (rawPlacement != null && String(rawPlacement).trim() !== '') {
    const placement = String(rawPlacement).trim().toLowerCase()
    if (placement !== 'system_prompt_append' && placement !== 'contents') {
      return `Google 系统提示词注入位置无效：${rawPlacement}`
    }
  }
  const tagIsVisible =
    cragGeminiInboundModeFromCompat(compat) !== 'strict_pure' &&
    cragGeminiSystemPlacementFromCompat(compat) === 'contents'
  const rawTag = compat?.craggemini_system_prompt_tag
  if (tagIsVisible && rawTag != null && String(rawTag).trim() !== '') {
    if (typeof rawTag !== 'string') {
      return `Google 系统提示词包装标签必须是字符串：${String(rawTag)}`
    }
    const tag = canonicalizeCragGeminiSystemPromptTagInput(rawTag)
    if (!CRAGGEMINI_SYSTEM_PROMPT_TAG_RE.test(tag)) {
      return `Google 系统提示词包装标签无效：${rawTag}（需字母开头，仅含字母、数字、下划线或连字符，最长 64 字符）`
    }
    if (isReservedCragGeminiSystemPromptTag(tag)) {
      return `Google 系统提示词包装标签不能使用宿主保留标签：${tag}`
    }
  }
  const rawRules = compat?.craggemini_system_prompt_rules
  if (rawRules != null) {
    if (!Array.isArray(rawRules)) {
      return 'Google 系统提示词规则必须是数组'
    }
    if (rawRules.length > CRAGGEMINI_RULE_MAX_COUNT) {
      return `Google 系统提示词规则最多 ${CRAGGEMINI_RULE_MAX_COUNT} 条`
    }
    const seenIds = new Set<string>()
    for (let i = 0; i < rawRules.length; i += 1) {
      const rule = rawRules[i] as Partial<CragGeminiSystemPromptRule>
      const problem = cragGeminiRuleProblem(rule, i)
      if (problem) return problem
      const id = String(rule.id).trim()
      if (seenIds.has(id)) return `第 ${i + 1} 条规则 ID 重复：${id}`
      seenIds.add(id)
    }
  }
  return null
}

function escapeRegExp(literal: string): string {
  return literal.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')
}

export function applyCragGeminiPreviewRules(
  text: string,
  rules: readonly CragGeminiSystemPromptRule[]
): string {
  let out = text
  for (const rule of rules) {
    if (!rule.enabled || !rule.pattern) continue
    const replacement = rule.action === 'remove' ? '' : rule.replacement
    if (rule.match_type === 'literal') {
      if (rule.case_sensitive) {
        out = out.split(rule.pattern).join(replacement)
      } else {
        const re = new RegExp(escapeRegExp(rule.pattern), 'gi')
        out = out.replace(re, () => replacement)
      }
      continue
    }
    if (validateCragGeminiRegex(rule.pattern)) continue
    try {
      const re = new RegExp(rule.pattern, rule.case_sensitive ? 'g' : 'gi')
      out = out.replace(re, replacement)
    } catch {
      // Ignore invalid regex during live typing; validation blocks save.
    }
  }
  return out
}

export function buildGoogleRawJsonPayload(
  mode: CragGeminiPersona,
  globalPrompt: string,
  withCaller: boolean,
  inboundMode: CragGeminiInboundSystemMode = 'default',
  rules: readonly CragGeminiSystemPromptRule[] = [],
  placement: CragGeminiSystemPlacement = 'contents',
  systemPromptTag: string = CRAGGEMINI_SYSTEM_PROMPT_TAG_DEFAULT
) {
  const isZero = mode === 'zero'
  const effectiveInboundMode: CragGeminiInboundSystemMode = isZero
    ? 'default'
    : inboundMode
  const trimmedGlobal = globalPrompt.trim()
  let callerSystem: string | undefined
  if (withCaller) {
    if (effectiveInboundMode === 'strict_pure') {
      callerSystem = undefined
    } else if (effectiveInboundMode === 'keyword_replace') {
      const filtered = applyCragGeminiPreviewRules(
        GOOGLE_PREVIEW_CALLER_SYSTEM,
        rules
      )
      callerSystem = filtered.trim() ? filtered : undefined
    } else {
      callerSystem = GOOGLE_PREVIEW_CALLER_SYSTEM
    }
  }
  const activeRules =
    effectiveInboundMode === 'keyword_replace'
      ? rules.filter((r) => r.enabled && r.pattern.trim())
      : []
  const placedInContents = !isZero && placement === 'contents'

  return {
    provider: 'google',
    mode,
    ...(effectiveInboundMode !== 'default'
      ? { inbound_system_mode: effectiveInboundMode }
      : {}),
    ...(placedInContents
      ? {
          system_placement: placement,
          ...(effectiveInboundMode === 'strict_pure'
            ? { effective_placement: 'stripped' }
            : {}),
        }
      : {}),
    ...(effectiveInboundMode === 'keyword_replace'
      ? { active_rule_count: activeRules.length }
      : {}),
    system_prompt: {
      official_base:
        mode === 'official_full'
          ? '<Google 官方系统提示词与工作区规则（锁定原样）>'
          : null,
      ...(isZero ? { target: 'custom_agent_system_prompt' } : {}),
      ...(trimmedGlobal ? { global_prompt: globalPrompt } : {}),
      ...(!placedInContents && callerSystem !== undefined
        ? { caller_system: callerSystem }
        : {}),
    },
    ...(placedInContents && callerSystem !== undefined
      ? {
          contents_attachment: {
            placement: 'first_user_message',
            wrapper: `<${systemPromptTag}>`,
            text: `<${systemPromptTag}>\n${callerSystem}\n</${systemPromptTag}>`,
          },
        }
      : {}),
  }
}

// ── Gemini WAF 429 前置净化与清洗（SSOT 契约，对应 routing.gemini.waf_sanitizer）──

export type GeminiWafCtfPolicy = 'auto' | 'harness_only' | 'all' | 'off'
export type GeminiWafTextDataUrlMode = 'attach' | 'omit' | 'keep'
export type GeminiWafCustomRuleScope = 'all' | 'prompt' | 'tools'
export type GeminiWafChannel = 'craggemini' | 'google_direct'
export type GeminiWafNormalizationMode = 'auto' | 'strict' | 'off'

export type GeminiWafCustomRule = {
  id: string
  label: string
  enabled: boolean
  scope: GeminiWafCustomRuleScope
  pattern: string
  replacement: string
}

export type GeminiWafSanitizerConfig = {
  enabled: boolean
  strip_billing_headers: boolean
  strip_ctf_policy: GeminiWafCtfPolicy
  rewrite_agent_guidelines: boolean
  rewrite_codemode: boolean
  text_data_url_mode: GeminiWafTextDataUrlMode
  sanitize_tools_description: boolean
  apply_to_google_direct: boolean
  custom_rules: GeminiWafCustomRule[]
}

export type GeminiWafCatalogTrack = {
  id: 'header' | 'system' | 'anchored'
  name: string
  scope: string
  code_protection: 'fenced_only' | 'fenced_and_inline'
  description: string
}

export type GeminiWafCatalogRuleGroup = {
  id: string
  track: 'header' | 'system' | 'anchored' | 'payload' | 'invariant'
  title: string
  summary: string
  rule_ids: string[]
  config_key: string | null
  channels: GeminiWafChannel[]
  examples?: string[]
}

export type GeminiWafCatalogLimits = {
  max_rules: number
  max_id_length: number
  max_label_length: number
  max_pattern_length: number
  max_replacement_length: number
  scopes: GeminiWafCustomRuleScope[]
  matching_semantics: string
}

export type GeminiWafCatalog = {
  version: string
  tracks: GeminiWafCatalogTrack[]
  rule_groups: GeminiWafCatalogRuleGroup[]
  invariants: {
    google_direct_exempt?: boolean
    google_direct_zero_antigravity_identity: boolean
    signed_thought_immutable: boolean
    kv_cache_prefix_stable: boolean
    fenced_code_protected: boolean
    tool_name_and_schema_immutable: boolean
  }
  custom_rule_limits: GeminiWafCatalogLimits
  env_precedence: {
    text_data_url_mode: string
    text_data_url_env_active: string | null
  }
  relationship_note: string
}

export type GeminiWafPreviewRequest = {
  channel?: GeminiWafChannel
  normalization_mode?: GeminiWafNormalizationMode
  prompt?: string
  user_message?: string
  tool_description?: string
  tool_name?: string
  config?: Partial<GeminiWafSanitizerConfig>
}

export type GeminiWafPreviewCustomMatch = {
  id: string
  label: string
  scope: GeminiWafCustomRuleScope
  match_count: number
  locations: ('prompt' | 'user_message' | 'tools')[]
}

export type GeminiWafPreviewResponse = {
  read_only: boolean
  channel: GeminiWafChannel
  normalization_mode: GeminiWafNormalizationMode
  effective_config: GeminiWafSanitizerConfig
  before: {
    prompt: string
    user_message: string
    tool_description: string
  }
  after: {
    prompt: string
    user_message: string
    tool_description: string
  }
  changed: boolean
  prompt_changed: boolean
  user_message_changed: boolean
  tool_description_changed: boolean
  rules_applied: string[]
  custom_matches: GeminiWafPreviewCustomMatch[]
  invariants: {
    antigravity_identity_injected: boolean
    tool_name_untouched: boolean
    tool_schema_untouched: boolean
  }
}

export type GeminiWafQuickPreset = {
  id: 'header' | 'fingerprint' | 'tools'
  title: string
  description: string
  rule: Omit<GeminiWafCustomRule, 'id' | 'enabled'>
}

export const GEMINI_WAF_MAX_RULES = 64
export const GEMINI_WAF_MAX_ID_LENGTH = 64
export const GEMINI_WAF_MAX_LABEL_LENGTH = 128
export const GEMINI_WAF_MAX_PATTERN_LENGTH = 8192
export const GEMINI_WAF_MAX_REPLACEMENT_LENGTH = 16384

export const GEMINI_WAF_CTF_POLICIES = [
  'auto',
  'harness_only',
  'all',
  'off',
] as const
export const GEMINI_WAF_TEXT_DATA_URL_MODES = [
  'attach',
  'omit',
  'keep',
] as const
export const GEMINI_WAF_CUSTOM_RULE_SCOPES = ['all', 'prompt', 'tools'] as const

const GEMINI_WAF_RULE_ID_RE = /^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$/

export const DEFAULT_GEMINI_WAF_CONFIG: GeminiWafSanitizerConfig = {
  enabled: true,
  strip_billing_headers: true,
  strip_ctf_policy: 'auto',
  rewrite_agent_guidelines: true,
  rewrite_codemode: true,
  text_data_url_mode: 'attach',
  sanitize_tools_description: true,
  apply_to_google_direct: false,
  custom_rules: [],
}

export const GEMINI_WAF_QUICK_PRESETS: readonly GeminiWafQuickPreset[] = [
  {
    id: 'header',
    title: '删除自定义计费头',
    description: '移除请求中夹带的自定义计费或客户端统计行',
    rule: {
      label: '删除自定义计费头',
      scope: 'prompt',
      pattern: 'x-custom-billing-header: *',
      replacement: '',
    },
  },
  {
    id: 'fingerprint',
    title: '替换客户端指纹',
    description: '将易触发风控的客户端自报家门改写为中性表述',
    rule: {
      label: '替换客户端指纹',
      scope: 'prompt',
      pattern: 'You are * CLI agent*',
      replacement: 'You are a helpful coding assistant.',
    },
  },
  {
    id: 'tools',
    title: '清理工具说明',
    description: '仅清理工具文字说明，不动工具名称与参数结构',
    rule: {
      label: '清理工具说明',
      scope: 'tools',
      pattern: 'Always invoke * automatically*',
      replacement: '',
    },
  },
]

function asRecord(value: unknown): Record<string, unknown> | null {
  if (!value || typeof value !== 'object' || Array.isArray(value)) return null
  return value as Record<string, unknown>
}

export function normalizeGeminiWafCtfPolicy(raw: unknown): GeminiWafCtfPolicy {
  const val = String(raw ?? '')
    .trim()
    .toLowerCase()
  if (val === 'harness_only' || val === 'all' || val === 'off') return val
  return 'auto'
}

export function normalizeGeminiWafTextDataUrlMode(
  raw: unknown
): GeminiWafTextDataUrlMode {
  const val = String(raw ?? '')
    .trim()
    .toLowerCase()
  if (val === 'omit' || val === 'keep') return val
  return 'attach'
}

export function normalizeGeminiWafCustomRuleScope(
  raw: unknown
): GeminiWafCustomRuleScope {
  const val = String(raw ?? '')
    .trim()
    .toLowerCase()
  if (val === 'prompt' || val === 'tools') return val
  return 'all'
}

export function normalizeGeminiWafCustomRule(
  raw: unknown,
  index = 0
): GeminiWafCustomRule {
  const obj = asRecord(raw) ?? {}
  const id =
    typeof obj.id === 'string' && obj.id.trim()
      ? obj.id.trim()
      : `waf-rule-${index + 1}`
  return {
    id,
    label: typeof obj.label === 'string' ? obj.label : '',
    enabled: obj.enabled !== false,
    scope: normalizeGeminiWafCustomRuleScope(obj.scope),
    pattern: typeof obj.pattern === 'string' ? obj.pattern : '',
    replacement: typeof obj.replacement === 'string' ? obj.replacement : '',
  }
}

export function normalizeGeminiWafConfig(
  raw: unknown
): GeminiWafSanitizerConfig {
  const obj = asRecord(raw) ?? {}
  const customRules = Array.isArray(obj.custom_rules)
    ? obj.custom_rules.map((item, idx) =>
        normalizeGeminiWafCustomRule(item, idx)
      )
    : []
  return {
    enabled: obj.enabled !== false,
    strip_billing_headers: obj.strip_billing_headers !== false,
    strip_ctf_policy: normalizeGeminiWafCtfPolicy(obj.strip_ctf_policy),
    rewrite_agent_guidelines: obj.rewrite_agent_guidelines !== false,
    rewrite_codemode: obj.rewrite_codemode !== false,
    text_data_url_mode: normalizeGeminiWafTextDataUrlMode(
      obj.text_data_url_mode
    ),
    sanitize_tools_description: obj.sanitize_tools_description !== false,
    // Google API Key 直连无条件豁免 WAF（原样透传），忽略历史配置中的 true。
    apply_to_google_direct: false,
    custom_rules: customRules,
  }
}

export function geminiWafConfigFromRouting(
  routing: Record<string, unknown> | undefined
): GeminiWafSanitizerConfig {
  const gemini = asRecord(routing?.gemini)
  return normalizeGeminiWafConfig(gemini?.waf_sanitizer)
}

export function geminiWafRawConfigFromRouting(
  routing: Record<string, unknown> | undefined
): unknown {
  const gemini = asRecord(routing?.gemini)
  return gemini?.waf_sanitizer
}

export function geminiWafCatalogFromRouting(
  routing: Record<string, unknown> | undefined
): GeminiWafCatalog | null {
  const raw = asRecord(routing?.gemini_waf_catalog)
  if (!raw || !Array.isArray(raw.tracks) || !Array.isArray(raw.rule_groups)) {
    return null
  }
  return raw as unknown as GeminiWafCatalog
}

export function createEmptyGeminiWafCustomRule(
  existing: readonly GeminiWafCustomRule[],
  preset?: GeminiWafQuickPreset['rule']
): GeminiWafCustomRule {
  const used = new Set(existing.map((r) => r.id))
  let seq = existing.length + 1
  while (used.has(`waf-rule-${seq}`)) seq += 1
  return {
    id: `waf-rule-${seq}`,
    label: preset?.label ?? '',
    enabled: true,
    scope: preset?.scope ?? 'all',
    pattern: preset?.pattern ?? '',
    replacement: preset?.replacement ?? '',
  }
}

export function isGeminiWafPureWildcardPattern(pattern: string): boolean {
  if (!pattern) return true
  let hasLiteral = false
  for (let i = 0; i < pattern.length; i += 1) {
    const ch = pattern[i]
    if (ch === '\\' && i + 1 < pattern.length) {
      const next = pattern[i + 1]
      if (
        next === 'n' ||
        next === 'r' ||
        next === 't' ||
        next === '\\' ||
        next === '*'
      ) {
        hasLiteral = true
        i += 1
        continue
      }
    }
    if (ch !== '*') {
      hasLiteral = true
    }
  }
  return !hasLiteral
}

export function geminiWafRuleLimits(catalog?: GeminiWafCatalog | null) {
  const limits = catalog?.custom_rule_limits
  return {
    max_rules: limits?.max_rules ?? GEMINI_WAF_MAX_RULES,
    max_id_length: limits?.max_id_length ?? GEMINI_WAF_MAX_ID_LENGTH,
    max_label_length: limits?.max_label_length ?? GEMINI_WAF_MAX_LABEL_LENGTH,
    max_pattern_length:
      limits?.max_pattern_length ?? GEMINI_WAF_MAX_PATTERN_LENGTH,
    max_replacement_length:
      limits?.max_replacement_length ?? GEMINI_WAF_MAX_REPLACEMENT_LENGTH,
  }
}

export function geminiWafCustomRuleProblem(
  rule: Partial<GeminiWafCustomRule> | undefined,
  index: number,
  catalog?: GeminiWafCatalog | null
): string | null {
  const limits = geminiWafRuleLimits(catalog)
  const labelPrefix = `第 ${index + 1} 条 WAF 规则`
  if (!rule || typeof rule !== 'object') return `${labelPrefix}格式无效`

  if (rule.id != null && String(rule.id).trim() !== '') {
    const id = String(rule.id).trim()
    if (id.length > limits.max_id_length) {
      return `${labelPrefix} ID 超过 ${limits.max_id_length} 字符`
    }
    if (!GEMINI_WAF_RULE_ID_RE.test(id)) {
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

export function geminiWafConfigProblem(
  rawConfig: unknown,
  catalog?: GeminiWafCatalog | null
): string | null {
  if (rawConfig == null) return null
  const obj = asRecord(rawConfig)
  if (!obj) return 'WAF 净化配置格式无效'

  const limits = geminiWafRuleLimits(catalog)

  if (obj.strip_ctf_policy != null && String(obj.strip_ctf_policy).trim()) {
    const policy = String(obj.strip_ctf_policy).trim().toLowerCase()
    if (
      policy !== 'auto' &&
      policy !== 'harness_only' &&
      policy !== 'all' &&
      policy !== 'off'
    ) {
      return `WAF 安全测试策略值无效：${String(obj.strip_ctf_policy)}`
    }
  }

  if (obj.text_data_url_mode != null && String(obj.text_data_url_mode).trim()) {
    const mode = String(obj.text_data_url_mode).trim().toLowerCase()
    if (mode !== 'attach' && mode !== 'omit' && mode !== 'keep') {
      return `WAF 文本 Data URL 模式无效：${String(obj.text_data_url_mode)}`
    }
  }

  const rawRules = obj.custom_rules
  if (rawRules != null) {
    if (!Array.isArray(rawRules)) return 'WAF 自定义规则必须是数组'
    if (rawRules.length > limits.max_rules) {
      return `WAF 自定义规则最多 ${limits.max_rules} 条`
    }
    const seenIds = new Set<string>()
    for (let i = 0; i < rawRules.length; i += 1) {
      const rule = rawRules[i] as Partial<GeminiWafCustomRule>
      const problem = geminiWafCustomRuleProblem(rule, i, catalog)
      if (problem) return problem
      const id = typeof rule.id === 'string' ? rule.id.trim() : ''
      if (id) {
        if (seenIds.has(id)) {
          return `第 ${i + 1} 条 WAF 规则 ID 重复：${id}`
        }
        seenIds.add(id)
      }
    }
  }

  return null
}

/** 保持 Google 面板文案干净，过滤内部内核/桥接代号。 */
export function sanitizeGoogleUiText(text: string): string {
  return text
    .replace(/\.systemPrompt\.append/gi, '系统提示词区')
    .replace(/contents\[0\]/gi, '首条用户消息前部')
    .replace(/\bsystemInstruction\b/gi, '官方系统提示词区')
    .replace(/custom agent 系统提示词(?:字段)?/gi, '系统提示词区')
    .replace(/CLI 入站 system 提示词/gi, '调用方系统提示词')
    .replace(/\bcraggemini_inbound_system_mode\b/gi, '调用方系统提示词处理')
    .replace(/\bcraggemini_system_prompt_rules\b/gi, '入站关键字规则')
    .replace(/\bcraggemini_system_placement\b/gi, '系统提示词注入位置')
    .replace(/\bcraggemini_system_prompt_tag\b/gi, '系统提示词包装标签')
    .replace(/\bcraggemini_custom_agent_profile\b/gi, '自定义 Agent 名称')
    .replace(/antigravity[\s-]*官方/gi, 'Google 官方')
    .replace(/零[\s]*antigravity[\s]*身份/gi, '零官方身份')
    .replace(/antigravity/gi, 'Google 官方')
    .replace(/craggemini[\s]*账号通道/gi, 'Google 账号通道')
    .replace(/craggemini[\s]*通道/gi, 'Google 账号通道')
    .replace(/craggemini/gi, 'Google 账号通道')
    .replace(/\bcrag\b/gi, 'Google 账号通道')
    .replace(/\blibagy_bridge\b/gi, 'Google 桥接层')
    .replace(/\bmodelapiinterface\b/gi, 'Google 接口')
    .replace(/\bModelRequest\b/g, '请求体')
    .replace(/\bagy\b/gi, 'Google')
}
