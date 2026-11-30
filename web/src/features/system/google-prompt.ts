import { PREVIEW_CALLER_SYSTEM } from '@/lib/persona-template'

type Compat = Record<string, unknown>
export type CragGeminiPersona = 'official_full' | 'zero'

export const CRAGGEMINI_SYSTEM_PROMPT_MAX = 32_768

export function cragGeminiPersonaFromCompat(
  compat: Compat | undefined
): CragGeminiPersona {
  return compat?.craggemini_persona_preset === 'zero' ? 'zero' : 'official_full'
}

export function cragGeminiGlobalPromptFromCompat(
  compat: Compat | undefined
): string {
  return typeof compat?.craggemini_system_prompt === 'string'
    ? compat.craggemini_system_prompt
    : ''
}

export function cragGeminiPromptProblem(
  compat: Compat | undefined
): string | null {
  if (
    cragGeminiGlobalPromptFromCompat(compat).length >
    CRAGGEMINI_SYSTEM_PROMPT_MAX
  )
    return `Google 全局系统提示词超过 ${CRAGGEMINI_SYSTEM_PROMPT_MAX} 字符`
  if (
    compat?.craggemini_normalize_identity != null &&
    typeof compat.craggemini_normalize_identity !== 'boolean'
  )
    return '内置身份归一化必须是开关值'
  if (
    compat?.craggemini_prompt_sideload != null &&
    !['off', 'auto', 'always'].includes(
      String(compat.craggemini_prompt_sideload)
    )
  )
    return '系统提示词侧载模式无效'
  if (
    compat?.craggemini_prompt_injection_scope != null &&
    !['explicit', 'leading'].includes(
      String(compat.craggemini_prompt_injection_scope)
    )
  )
    return '注入区识别范围无效'
  if (
    compat?.craggemini_prompt_rewrite_order != null &&
    !['before_identity', 'after_identity'].includes(
      String(compat.craggemini_prompt_rewrite_order)
    )
  )
    return '自定义规则执行顺序无效'
  const rules = compat?.craggemini_prompt_rewrite_rules
  if (rules == null) return null
  if (!Array.isArray(rules)) return '提示词清理规则必须是数组'
  const ids = new Set<string>()
  for (const [index, rule] of rules.entries()) {
    if (
      !rule ||
      typeof rule !== 'object' ||
      Array.isArray(rule) ||
      typeof rule.id !== 'string' ||
      !/^[a-zA-Z0-9_-]{1,64}$/.test(rule.id) ||
      ids.has(rule.id) ||
      typeof rule.pattern !== 'string' ||
      !rule.pattern.trim() ||
      rule.pattern.length > 512 ||
      typeof rule.replacement !== 'string' ||
      rule.replacement.length > 2048 ||
      !['all', 'prompt', 'tools'].includes(rule.scope ?? 'all') ||
      !['literal', 'glob'].includes(rule.matching ?? 'literal') ||
      (rule.matching === 'glob' && /^\**$/.test(rule.pattern)) ||
      (rule.inlineCode != null && typeof rule.inlineCode !== 'boolean') ||
      (rule.enabled != null && typeof rule.enabled !== 'boolean')
    )
      return `提示词清理规则 ${index + 1} 无效，请检查匹配文本、长度和作用范围`
    ids.add(rule.id)
  }
  return null
}

export function buildGoogleRawJsonPayload(
  mode: CragGeminiPersona,
  globalPrompt: string,
  withCaller: boolean
) {
  const trimmedGlobal = globalPrompt.trim()
  return {
    provider: 'google',
    mode,
    system_prompt: {
      official_base:
        mode === 'official_full'
          ? '<Google 官方系统提示词与工作区规则（锁定原样）>'
          : null,
      ...(trimmedGlobal ? { global_prompt: globalPrompt } : {}),
      ...(withCaller ? { caller_system: PREVIEW_CALLER_SYSTEM } : {}),
    },
  }
}

export type PromptRewriteRule = {
  id: string
  pattern: string
  replacement: string
  scope?: 'all' | 'prompt' | 'tools'
  enabled?: boolean
  inlineCode?: boolean
  matching?: 'literal' | 'glob'
}
