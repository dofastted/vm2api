import { decodeGlobReplacement, globMatches, globTokens } from './prompt-glob.mjs'

/** Bounded literal and AM-style glob operator rules. */
export const PROMPT_REWRITE_MAX_PATTERN = 512
export const PROMPT_REWRITE_MAX_REPLACEMENT = 2048
const SCOPES = new Set(['all', 'prompt', 'tools'])

export function validatePromptRewriteRules(raw) {
  if (!Array.isArray(raw)) {
    return ['提示词清理规则必须是数组']
  }
  const problems = []
  const ids = new Set()
  for (const [index, rule] of raw.entries()) {
    const label = `提示词清理规则 ${index + 1}`
    if (!rule || typeof rule !== 'object' || Array.isArray(rule)) {
      problems.push(`${label} 必须是对象`)
      continue
    }
    if (typeof rule.id !== 'string' || !/^[a-zA-Z0-9_-]{1,64}$/.test(rule.id) || ids.has(rule.id)) {
      problems.push(`${label} id 必须是唯一的 1–64 位字母、数字、下划线或连字符`)
    }
    ids.add(rule.id)
    if (typeof rule.pattern !== 'string' || !rule.pattern.trim() || rule.pattern.length > PROMPT_REWRITE_MAX_PATTERN) {
      problems.push(`${label} 匹配文本必须为 1–${PROMPT_REWRITE_MAX_PATTERN} 字符`)
    }
    if (typeof rule.replacement !== 'string' || rule.replacement.length > PROMPT_REWRITE_MAX_REPLACEMENT) {
      problems.push(`${label} 替换文本必须为最多 ${PROMPT_REWRITE_MAX_REPLACEMENT} 字符的字符串`)
    }
    if (!['literal', 'glob'].includes(rule.matching ?? 'literal'))
      problems.push(`${label} matching 必须是 literal / glob`)
    if (
      rule.matching === 'glob' &&
      typeof rule.pattern === 'string' &&
      globTokens(rule.pattern).every((token) => token === null)
    ) {
      problems.push(`${label} 通配符不能匹配空文本`)
    }
    if (!SCOPES.has(rule.scope ?? 'all')) problems.push(`${label} scope 必须是 all / prompt / tools`)
    if (rule.inlineCode != null && typeof rule.inlineCode !== 'boolean')
      problems.push(`${label} inlineCode 必须是布尔值`)
    if (rule.enabled != null && typeof rule.enabled !== 'boolean') problems.push(`${label} enabled 必须是布尔值`)
  }
  return problems
}

export function normalizePromptRewriteRules(raw) {
  if (raw == null) return []
  const problems = validatePromptRewriteRules(raw)
  if (problems.length) throw new TypeError(problems.join('；'))
  return raw
    .filter((rule) => rule.enabled !== false)
    .map((rule) => ({
      id: rule.id,
      pattern: rule.pattern,
      replacement: rule.replacement,
      scope: rule.scope ?? 'all',
      ...(rule.inlineCode != null ? { inlineCode: rule.inlineCode } : {}),
      ...(rule.matching ? { matching: rule.matching } : {}),
    }))
}

export function createPromptRewriteBudget() {
  return { growth: 32768, matches: 10000, work: 64_000_000 }
}

function budgetError() {
  return Object.assign(new Error('Prompt rewrite rules exceed the request replacement budget.'), {
    code: 'gemini_inference_bad_input',
    status: 400,
    retryable: false,
    failoverable: false,
  })
}

export function consumePromptRewriteWork(budget, amount) {
  budget.work -= amount
  if (budget.work < 0) throw budgetError()
}

export function rewritePromptSegment(text, rules, scope, appliedRules, budget) {
  let out = text
  for (const rule of rules || []) {
    if (rule.enabled === false || (rule.scope !== 'all' && rule.scope !== scope)) continue
    const replacement = rule.matching === 'glob' ? decodeGlobReplacement(rule.replacement) : rule.replacement
    if (rule.matching !== 'glob' && rule.pattern === replacement) continue
    let matches
    if (rule.matching === 'glob') {
      try {
        matches = globMatches(out, rule.pattern, budget)
      } catch (error) {
        if (error.message === 'prompt_glob_budget') throw budgetError()
        throw error
      }
    } else {
      consumePromptRewriteWork(budget, out.length + rule.pattern.length + 1)
      matches = []
      for (
        let start = out.indexOf(rule.pattern);
        start >= 0;
        start = out.indexOf(rule.pattern, start + rule.pattern.length)
      ) {
        matches.push([start, start + rule.pattern.length])
        if (matches.length > budget.matches) throw budgetError()
      }
    }
    if (!matches.length) continue
    const chunks = []
    let last = 0
    for (const [start, end] of matches) {
      budget.matches--
      budget.growth -= Math.max(0, replacement.length - (end - start))
      if (budget.matches < 0 || budget.growth < 0) throw budgetError()
      chunks.push(out.slice(last, start), replacement)
      last = end
    }
    chunks.push(out.slice(last))
    const next = chunks.join('')
    if (next !== out) appliedRules.add(`custom:${rule.id}`)
    out = next
  }
  return out
}
