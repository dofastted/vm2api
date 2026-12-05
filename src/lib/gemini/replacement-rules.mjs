/**
 * Configurable CRAGGemini (Google / Antigravity) prompt & content replacement rules.
 *
 * Blank by default (`enabled: false`, `rules: []`) — no hardcoded preset rules.
 * Supports `literal`, `wildcard`, and `regex` modes across two scopes:
 * - `system`: applies to outbound system prompt text (`craggemini_system_prompt` and
 *   inbound caller system, including before `<attached_system_prompt>` wrapping).
 * - `all`: applies to outbound system text AND all conversation message text parts
 *   (user/assistant/model text, string/text tool_result content) and tool descriptions.
 *
 * Applies ONLY to Google / Antigravity (`target === 'antigravity'`) requests; never
 * applied to direct official Gemini API key requests (`target !== 'antigravity'`).
 */

import crypto from 'node:crypto'

export const CRAGGEMINI_REPLACEMENT_RULE_SCOPES = Object.freeze(['system', 'all'])
export const CRAGGEMINI_REPLACEMENT_RULE_MODES = Object.freeze(['literal', 'wildcard', 'regex'])
export const CRAGGEMINI_REPLACEMENT_RULE_FLAGS = Object.freeze(['g', 'i', 'm', 's', 'u'])

export const CRAGGEMINI_REPLACEMENT_RULE_LIMITS = Object.freeze({
  maxRules: 64,
  maxIdLength: 64,
  maxPatternLength: 512,
  maxReplacementLength: 2048,
  maxNoteLength: 256,
  maxOutputBytes: 256 * 1024,
})

const ALLOWED_FLAG_SET = new Set(CRAGGEMINI_REPLACEMENT_RULE_FLAGS)

const SYSTEM_SCOPE_ALIASES = new Set(['system', 'prompt', '提示词', '系统'])
const ALL_SCOPE_ALIASES = new Set(['all', 'global', '全部', '全局'])

function asPlainObject(raw) {
  return raw && typeof raw === 'object' && !Array.isArray(raw) ? raw : null
}

function escapeRegExpLiteral(text) {
  return String(text).replace(/[.*+?^${}()|[\]\\]/g, '\\$&')
}

function wildcardToRegExpSource(pattern) {
  const collapsed = String(pattern).replace(/\*+/g, '*')
  return collapsed.replace(/[.+?^${}()|[\]\\]/g, '\\$&').replace(/\*/g, '[^\\r\\n]*')
}

export function parseCragGeminiReplacementScope(value) {
  if (value === undefined || value === null) return 'system'
  if (typeof value !== 'string') return null
  const trimmed = value.trim()
  if (!trimmed) return 'system'
  const lower = trimmed.toLowerCase()
  if (SYSTEM_SCOPE_ALIASES.has(lower) || SYSTEM_SCOPE_ALIASES.has(trimmed)) return 'system'
  if (ALL_SCOPE_ALIASES.has(lower) || ALL_SCOPE_ALIASES.has(trimmed)) return 'all'
  return null
}

export function normalizeCragGeminiReplacementScope(value) {
  return parseCragGeminiReplacementScope(value) ?? 'system'
}

export function parseCragGeminiReplacementMode(value) {
  if (value === undefined || value === null) return 'literal'
  if (typeof value !== 'string') return null
  const lower = value.trim().toLowerCase()
  if (!lower) return 'literal'
  if (CRAGGEMINI_REPLACEMENT_RULE_MODES.includes(lower)) return lower
  return null
}

export function normalizeCragGeminiReplacementMode(value) {
  return parseCragGeminiReplacementMode(value) ?? 'literal'
}

export function normalizeCragGeminiReplacementFlags(flags, mode = 'literal') {
  const normalizedMode = normalizeCragGeminiReplacementMode(mode)
  if (flags === undefined || flags === null || typeof flags !== 'string') {
    return normalizedMode === 'literal' ? 'g' : 'gi'
  }
  const seen = new Set()
  let out = ''
  for (const ch of flags) {
    if (ALLOWED_FLAG_SET.has(ch) && !seen.has(ch)) {
      seen.add(ch)
      out += ch
    }
  }
  return out.includes('g') ? out : `g${out}`
}

function readQuantifierInfo(pattern, index) {
  const ch = pattern[index]
  if (ch === '*' || ch === '+') {
    const lazy = pattern[index + 1] === '?'
    return {
      end: index + (lazy ? 2 : 1),
      repeating: true,
      possessive: !lazy && pattern[index + 1] === '+',
    }
  }
  if (ch === '?') {
    const lazy = pattern[index + 1] === '?'
    return {
      end: index + (lazy ? 2 : 1),
      repeating: false,
      possessive: !lazy && pattern[index + 1] === '+',
    }
  }
  if (ch === '{') {
    const match = /^\{(\d+)(?:,(\d*))?\}/.exec(pattern.slice(index))
    if (!match) return null
    const min = Number.parseInt(match[1], 10)
    const max =
      match[2] === undefined ? min : match[2] === '' ? Number.POSITIVE_INFINITY : Number.parseInt(match[2], 10)
    const afterBrace = index + match[0].length
    const lazy = pattern[afterBrace] === '?'
    return {
      end: afterBrace + (lazy ? 1 : 0),
      repeating: max > 1,
      possessive: !lazy && pattern[afterBrace] === '+',
    }
  }
  return null
}

/**
 * Static ReDoS + RE2-compatible safety check for regex replacement rules.
 * Rejects invalid syntax, lookarounds, atomic/conditional groups, backreferences,
 * possessive quantifiers, nested quantifiers, quantified alternations, repeated
 * unbounded wildcards, and empty-matching patterns.
 */
export function assertSafeCragGeminiRegex(pattern, flags = 'gi', path = 'pattern') {
  if (typeof pattern !== 'string' || !pattern) {
    throw new TypeError(`${path} 必须是非空字符串`)
  }
  if (pattern.length > CRAGGEMINI_REPLACEMENT_RULE_LIMITS.maxPatternLength) {
    throw new TypeError(`${path} 长度不能超过 ${CRAGGEMINI_REPLACEMENT_RULE_LIMITS.maxPatternLength} 字符`)
  }

  let inClass = false
  let classStart = -1
  let escaped = false
  let unboundedWildcards = 0
  const stack = [{ hasQuantifier: false, hasAlternation: false }]

  for (let i = 0; i < pattern.length; i += 1) {
    const ch = pattern[i]
    if (escaped) {
      if (!inClass) {
        if (ch >= '1' && ch <= '9') {
          throw new TypeError(`${path} 不允许反向引用 \\${ch}（ReDoS / RE2 兼容防护）`)
        }
        if (ch === 'k' && pattern[i + 1] === '<') {
          throw new TypeError(`${path} 不允许命名反向引用 \\k<...>（ReDoS / RE2 兼容防护）`)
        }
      }
      escaped = false
      continue
    }
    if (ch === '\\') {
      escaped = true
      continue
    }
    if (inClass) {
      if (ch === ']' && i > classStart) {
        inClass = false
        classStart = -1
        const q = readQuantifierInfo(pattern, i + 1)
        if (q) {
          if (q.possessive) throw new TypeError(`${path} 不支持占有量词`)
          if (q.repeating) stack[stack.length - 1].hasQuantifier = true
          i = q.end - 1
        }
      }
      continue
    }
    if (ch === '[') {
      inClass = true
      classStart = i + 1
      if (pattern[classStart] === '^') classStart += 1
      continue
    }
    if (ch === '(') {
      if (pattern[i + 1] === '?') {
        const next = pattern[i + 2]
        if (next === '=' || next === '!' || next === '>' || next === '(') {
          throw new TypeError(`${path} 不允许环视/原子组语法（ReDoS / RE2 兼容防护）`)
        }
        if (next === '<') {
          if (pattern[i + 3] === '=' || pattern[i + 3] === '!') {
            throw new TypeError(`${path} 不允许后行断言语法（ReDoS / RE2 兼容防护）`)
          }
          throw new TypeError(`${path} 不允许命名捕获组 (?<...>)（RE2 兼容防护，请使用普通捕获组 (...)）`)
        }
      }
      stack.push({ hasQuantifier: false, hasAlternation: false })
      continue
    }
    if (ch === '|') {
      stack[stack.length - 1].hasAlternation = true
      continue
    }
    if (ch === ')') {
      if (stack.length <= 1) {
        throw new TypeError(`${path} 存在未匹配的右括号`)
      }
      const group = stack.pop()
      const parent = stack[stack.length - 1]
      const q = readQuantifierInfo(pattern, i + 1)
      if (q) {
        if (q.possessive) throw new TypeError(`${path} 不支持占有量词`)
        if (q.repeating && group.hasQuantifier) {
          throw new TypeError(`${path} 存在嵌套量词，可能触发 ReDoS`)
        }
        if (q.repeating && group.hasAlternation) {
          throw new TypeError(`${path} 存在带重复量词的分支分组，可能触发 ReDoS`)
        }
        if (q.repeating) parent.hasQuantifier = true
        i = q.end - 1
      }
      if (group.hasQuantifier) parent.hasQuantifier = true
      continue
    }
    if (ch === '.') {
      const q = readQuantifierInfo(pattern, i + 1)
      if (q) {
        if (q.possessive) throw new TypeError(`${path} 不支持占有量词`)
        if (q.repeating) {
          stack[stack.length - 1].hasQuantifier = true
          unboundedWildcards += 1
          if (unboundedWildcards > 1) {
            throw new TypeError(`${path} 包含多个重复通配符 .* / .+，可能触发二次方回溯`)
          }
        }
        i = q.end - 1
      }
      continue
    }
    const q = readQuantifierInfo(pattern, i)
    if (q) {
      if (q.possessive) throw new TypeError(`${path} 不支持占有量词`)
      if (q.repeating) stack[stack.length - 1].hasQuantifier = true
      i = q.end - 1
    }
  }

  let compiled
  try {
    compiled = new RegExp(pattern, normalizeCragGeminiReplacementFlags(flags, 'regex'))
  } catch (err) {
    throw new TypeError(`${path} 不是合法的正则表达式: ${err.message}`)
  }

  compiled.lastIndex = 0
  if (compiled.test('')) {
    throw new TypeError(`${path} 不允许匹配空字符串`)
  }
  compiled.lastIndex = 0
  return compiled
}

function compileRuleRegExp(mode, pattern, flags, path = 'pattern') {
  if (mode === 'regex') {
    return assertSafeCragGeminiRegex(pattern, flags, path)
  }
  if (mode === 'wildcard') {
    const execFlags = normalizeCragGeminiReplacementFlags(flags, 'wildcard')
    const source = wildcardToRegExpSource(pattern)
    let compiled
    try {
      compiled = new RegExp(source, execFlags)
    } catch (err) {
      throw new TypeError(`${path} 通配符编译失败: ${err.message}`)
    }
    compiled.lastIndex = 0
    if (compiled.test('')) {
      throw new TypeError(`${path} 不允许匹配空字符串`)
    }
    compiled.lastIndex = 0
    return compiled
  }
  // literal
  const execFlags = normalizeCragGeminiReplacementFlags(flags, 'literal').includes('i') ? 'gi' : 'g'
  return new RegExp(escapeRegExpLiteral(pattern), execFlags)
}

/**
 * Normalize an array of replacement rule objects into canonical form.
 * Supports import aliases: `find` -> `pattern`, `replace` -> `replacement`,
 * and scope aliases (`prompt`/`提示词`/`系统` -> `system`, `global`/`全部`/`全局` -> `all`).
 */
export function normalizeCragGeminiReplacementRules(raw) {
  if (!Array.isArray(raw) || raw.length === 0) return []
  const out = []
  const usedIds = new Set()
  let autoCounter = 1

  for (let i = 0; i < raw.length && out.length < CRAGGEMINI_REPLACEMENT_RULE_LIMITS.maxRules; i += 1) {
    const item = asPlainObject(raw[i])
    if (!item) continue
    const rawPattern = item.pattern !== undefined ? item.pattern : item.find
    if (typeof rawPattern !== 'string' || !rawPattern) continue
    const pattern = rawPattern.slice(0, CRAGGEMINI_REPLACEMENT_RULE_LIMITS.maxPatternLength)
    const rawReplacement = item.replacement !== undefined ? item.replacement : item.replace
    const replacement =
      typeof rawReplacement === 'string'
        ? rawReplacement.slice(0, CRAGGEMINI_REPLACEMENT_RULE_LIMITS.maxReplacementLength)
        : ''
    const mode = normalizeCragGeminiReplacementMode(item.mode)
    const scope = normalizeCragGeminiReplacementScope(item.scope)
    const flags = normalizeCragGeminiReplacementFlags(item.flags, mode)
    const enabled = item.enabled !== false
    const note =
      typeof item.note === 'string' ? item.note.slice(0, CRAGGEMINI_REPLACEMENT_RULE_LIMITS.maxNoteLength) : ''

    let id = typeof item.id === 'string' ? item.id.trim().slice(0, CRAGGEMINI_REPLACEMENT_RULE_LIMITS.maxIdLength) : ''
    if (!id || usedIds.has(id)) {
      while (usedIds.has(`rule-${autoCounter}`)) autoCounter += 1
      id = `rule-${autoCounter}`
      autoCounter += 1
    }
    usedIds.add(id)

    out.push({
      id,
      enabled,
      scope,
      mode,
      pattern,
      flags,
      replacement,
      note,
    })
  }
  return out
}

/**
 * Strict validation for `compatibility.craggemini_replacement_rules`.
 * Returns an array of human-readable problem strings (empty means valid).
 */
export function validateCragGeminiReplacementRules(raw, pathPrefix = 'craggemini_replacement_rules') {
  const problems = []
  if (!Array.isArray(raw)) {
    problems.push(`${pathPrefix} 必须是数组`)
    return problems
  }
  if (raw.length > CRAGGEMINI_REPLACEMENT_RULE_LIMITS.maxRules) {
    problems.push(`${pathPrefix} 最多允许 ${CRAGGEMINI_REPLACEMENT_RULE_LIMITS.maxRules} 条规则，收到 ${raw.length}`)
  }

  for (let i = 0; i < raw.length; i += 1) {
    const item = asPlainObject(raw[i])
    const base = `${pathPrefix}[${i}]`
    if (!item) {
      problems.push(`${base} 必须是对象`)
      continue
    }
    if (item.id !== undefined) {
      if (typeof item.id !== 'string') {
        problems.push(`${base}.id 必须是字符串`)
      } else if (item.id.trim().length > CRAGGEMINI_REPLACEMENT_RULE_LIMITS.maxIdLength) {
        problems.push(`${base}.id 长度不能超过 ${CRAGGEMINI_REPLACEMENT_RULE_LIMITS.maxIdLength} 字符`)
      }
    }
    if (item.enabled !== undefined && typeof item.enabled !== 'boolean') {
      problems.push(`${base}.enabled 必须是布尔值`)
    }

    const scope = parseCragGeminiReplacementScope(item.scope)
    if (scope === null) {
      problems.push(`${base}.scope 必须是 system / all，收到 ${String(item.scope)}`)
    }

    const mode = parseCragGeminiReplacementMode(item.mode)
    if (mode === null) {
      problems.push(`${base}.mode 必须是 literal / wildcard / regex，收到 ${String(item.mode)}`)
    }

    const rawPattern = item.pattern !== undefined ? item.pattern : item.find
    let patternOk = true
    if (typeof rawPattern !== 'string' || !rawPattern) {
      problems.push(`${base}.pattern 必须是非空字符串`)
      patternOk = false
    } else if (rawPattern.length > CRAGGEMINI_REPLACEMENT_RULE_LIMITS.maxPatternLength) {
      problems.push(`${base}.pattern 长度不能超过 ${CRAGGEMINI_REPLACEMENT_RULE_LIMITS.maxPatternLength} 字符`)
      patternOk = false
    }

    const rawReplacement = item.replacement !== undefined ? item.replacement : item.replace
    if (rawReplacement !== undefined) {
      if (typeof rawReplacement !== 'string') {
        problems.push(`${base}.replacement 必须是字符串`)
      } else if (rawReplacement.length > CRAGGEMINI_REPLACEMENT_RULE_LIMITS.maxReplacementLength) {
        problems.push(
          `${base}.replacement 长度不能超过 ${CRAGGEMINI_REPLACEMENT_RULE_LIMITS.maxReplacementLength} 字符`,
        )
      }
    }

    if (item.note !== undefined) {
      if (typeof item.note !== 'string') {
        problems.push(`${base}.note 必须是字符串`)
      } else if (item.note.length > CRAGGEMINI_REPLACEMENT_RULE_LIMITS.maxNoteLength) {
        problems.push(`${base}.note 长度不能超过 ${CRAGGEMINI_REPLACEMENT_RULE_LIMITS.maxNoteLength} 字符`)
      }
    }

    let flagsOk = true
    if (item.flags !== undefined) {
      if (typeof item.flags !== 'string') {
        problems.push(`${base}.flags 必须是字符串`)
        flagsOk = false
      } else {
        const seen = new Set()
        for (const ch of item.flags) {
          if (!ALLOWED_FLAG_SET.has(ch) || seen.has(ch)) {
            problems.push(`${base}.flags 仅允许不重复的 g/i/m/s/u 标志，收到 ${item.flags}`)
            flagsOk = false
            break
          }
          seen.add(ch)
        }
      }
    }

    if (patternOk && mode !== null && flagsOk) {
      try {
        compileRuleRegExp(mode, rawPattern, item.flags, `${base}.pattern`)
      } catch (err) {
        problems.push(err.message)
      }
    }
  }

  return problems
}

function expandRegexReplacement(template, match, args) {
  if (!template || !template.includes('$')) return template
  const hasNamedGroups = args.length > 0 && typeof args[args.length - 1] === 'object' && args[args.length - 1] !== null
  const captureCount = Math.max(0, args.length - (hasNamedGroups ? 3 : 2))

  let out = ''
  for (let i = 0; i < template.length; ) {
    if (template[i] === '$' && i + 1 < template.length) {
      const next = template[i + 1]
      if (next === '$') {
        out += '$'
        i += 2
        continue
      }
      if (next === '&') {
        out += match
        i += 2
        continue
      }
      if (next >= '0' && next <= '9') {
        if (i + 2 < template.length && template[i + 2] >= '0' && template[i + 2] <= '9') {
          const twoDigit = Number.parseInt(template.slice(i + 1, i + 3), 10)
          if (twoDigit >= 1 && twoDigit <= captureCount) {
            out += args[twoDigit - 1] ?? ''
            i += 3
            continue
          }
        }
        const oneDigit = Number.parseInt(next, 10)
        if (oneDigit >= 1 && oneDigit <= captureCount) {
          out += args[oneDigit - 1] ?? ''
          i += 2
          continue
        }
      }
    }
    out += template[i]
    i += 1
  }
  return out
}

/**
 * Compile normalized replacement rules into an executable bundle partitioned by scope.
 * Returns `null` when disabled or when no valid enabled rules exist.
 */
export function compileCragGeminiReplacementRules(rules, { enabled = true } = {}) {
  if (!enabled || !Array.isArray(rules) || rules.length === 0) return null
  const normalized = normalizeCragGeminiReplacementRules(rules)
  const systemRules = []
  const allRules = []

  for (const rule of normalized) {
    if (!rule.enabled) continue
    let re
    try {
      re = compileRuleRegExp(rule.mode, rule.pattern, rule.flags)
    } catch {
      continue
    }
    const entry = {
      id: rule.id,
      scope: rule.scope,
      mode: rule.mode,
      re,
      replacement: rule.replacement,
    }
    systemRules.push(entry)
    if (rule.scope === 'all') {
      allRules.push(entry)
    }
  }

  if (systemRules.length === 0 && allRules.length === 0) return null
  return {
    enabled: true,
    systemRules,
    allRules,
  }
}

/**
 * Apply compiled replacement rules to a single text string for the given execution scope:
 * - `scope: 'system'` runs rules with `rule.scope === 'system'` OR `rule.scope === 'all'`.
 * - `scope: 'all'` runs rules with `rule.scope === 'all'` only.
 * Enforces the 256 KB per-text-field output size cap.
 */
export function applyCragGeminiReplacementRules(text, compiled, { scope = 'system', appliedRules = null } = {}) {
  if (typeof text !== 'string' || !text || !compiled) return text
  const list = scope === 'all' ? compiled.allRules : compiled.systemRules
  if (!Array.isArray(list) || list.length === 0) return text

  let current = text
  for (const rule of list) {
    rule.re.lastIndex = 0
    const next =
      rule.mode === 'regex'
        ? current.replace(rule.re, (match, ...args) => expandRegexReplacement(rule.replacement, match, args))
        : current.replace(rule.re, () => rule.replacement)
    rule.re.lastIndex = 0
    if (next !== current) {
      if (
        next.length > current.length &&
        Buffer.byteLength(next, 'utf8') > CRAGGEMINI_REPLACEMENT_RULE_LIMITS.maxOutputBytes
      ) {
        continue
      }
      current = next
      if (appliedRules instanceof Set) {
        appliedRules.add('craggemini_replacement_rules')
      }
    }
  }
  return current
}

/**
 * Recursively apply `all`-scope replacement rules to string leaf values inside
 * structured tool-result payloads (e.g. Gemini `functionResponse.response`).
 */
export function applyCragGeminiReplacementRulesDeep(value, compiled, opts = {}, depth = 0) {
  if (!compiled || !compiled.allRules?.length || depth > 16 || value == null) return value
  if (typeof value === 'string') {
    return applyCragGeminiReplacementRules(value, compiled, { ...opts, scope: 'all' })
  }
  if (Array.isArray(value)) {
    let changed = false
    const next = value.map((item) => {
      const mapped = applyCragGeminiReplacementRulesDeep(item, compiled, opts, depth + 1)
      if (mapped !== item) changed = true
      return mapped
    })
    return changed ? next : value
  }
  if (typeof value === 'object') {
    let changed = false
    const next = {}
    for (const [k, v] of Object.entries(value)) {
      const mapped = applyCragGeminiReplacementRulesDeep(v, compiled, opts, depth + 1)
      if (mapped !== v) changed = true
      next[k] = mapped
    }
    return changed ? next : value
  }
  return value
}

/**
 * Convert legacy `#2941` `craggemini_system_prompt_rules` entries
 * (`{ id, enabled, match_type, pattern, action, replacement, case_sensitive }`)
 * into canonical `craggemini_replacement_rules` entries (`scope: 'system'`).
 */
export function convertLegacyCragGeminiSystemPromptRules(legacyRules) {
  if (!Array.isArray(legacyRules) || legacyRules.length === 0) return []
  const mapped = []
  for (const item of legacyRules) {
    const obj = asPlainObject(item)
    if (!obj || typeof obj.pattern !== 'string' || !obj.pattern) continue
    const mode = obj.match_type === 'regex' ? 'regex' : 'literal'
    const action = obj.action === 'replace' ? 'replace' : 'remove'
    const flags = obj.case_sensitive === true ? 'g' : 'gi'
    mapped.push({
      id: typeof obj.id === 'string' ? obj.id : undefined,
      enabled: obj.enabled !== false,
      scope: 'system',
      mode,
      pattern: obj.pattern,
      flags,
      replacement: action === 'remove' ? '' : typeof obj.replacement === 'string' ? obj.replacement : '',
      note: '',
    })
  }
  return normalizeCragGeminiReplacementRules(mapped)
}

/**
 * Deterministic short fingerprint for caching (`canonKey` / `cacheKey`).
 */
export function cragGeminiReplacementRulesFingerprint(enabled, rules) {
  if (!enabled || !Array.isArray(rules) || rules.length === 0) return 'off'
  const active = normalizeCragGeminiReplacementRules(rules).filter((r) => r.enabled)
  if (active.length === 0) return 'off'
  const canonical = active.map((r) => [r.id, r.scope, r.mode, r.pattern, r.flags, r.replacement])
  return crypto.createHash('sha256').update(JSON.stringify(canonical), 'utf8').digest('hex').slice(0, 16)
}
