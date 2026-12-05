import { PREVIEW_CALLER_SYSTEM } from '@/lib/persona-template'

type Compat = Record<string, unknown>
export type CragGeminiPersona = 'official_full' | 'zero'
export type CragGeminiInboundSystemMode =
  'default' | 'strict_pure' | 'keyword_replace'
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
  const raw = String(compat?.craggemini_persona_preset ?? '')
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
  const rawMode = compat?.craggemini_inbound_system_mode
  if (rawMode != null && String(rawMode).trim() !== '') {
    const mode = String(rawMode).trim().toLowerCase()
    if (
      mode !== 'default' &&
      mode !== 'strict_pure' &&
      mode !== 'keyword_replace'
    ) {
      return `Google 入站系统提示词模式无效：${rawMode}`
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
  rules: readonly CragGeminiSystemPromptRule[] = []
) {
  const trimmedGlobal = globalPrompt.trim()
  let callerSystem: string | undefined
  if (withCaller) {
    if (inboundMode === 'strict_pure') {
      callerSystem = undefined
    } else if (inboundMode === 'keyword_replace') {
      const filtered = applyCragGeminiPreviewRules(PREVIEW_CALLER_SYSTEM, rules)
      callerSystem = filtered.trim() ? filtered : undefined
    } else {
      callerSystem = PREVIEW_CALLER_SYSTEM
    }
  }
  const activeRules =
    inboundMode === 'keyword_replace'
      ? rules.filter((r) => r.enabled && r.pattern.trim())
      : []

  return {
    provider: 'google',
    mode,
    ...(inboundMode !== 'default' ? { inbound_system_mode: inboundMode } : {}),
    ...(inboundMode === 'keyword_replace'
      ? { active_rule_count: activeRules.length }
      : {}),
    system_prompt: {
      official_base:
        mode === 'official_full'
          ? '<Google 官方系统提示词与工作区规则（锁定原样）>'
          : null,
      ...(trimmedGlobal ? { global_prompt: globalPrompt } : {}),
      ...(callerSystem !== undefined ? { caller_system: callerSystem } : {}),
    },
  }
}
