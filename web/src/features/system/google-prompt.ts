import { PREVIEW_CALLER_SYSTEM } from '@/lib/persona-template'

type Compat = Record<string, unknown>
export type CragGeminiPersona = 'official_full' | 'zero'
export type CragGeminiInboundSystemPlacement =
  'system' | 'user_attachment' | 'strip'
export type CragGeminiReplacementScope = 'system' | 'all'
export type CragGeminiReplacementMode = 'literal' | 'wildcard' | 'regex'

export type CragGeminiReplacementRule = {
  id: string
  enabled: boolean
  scope: CragGeminiReplacementScope
  mode: CragGeminiReplacementMode
  pattern: string
  flags: string
  replacement: string
  note?: string
}

export const CRAGGEMINI_SYSTEM_PROMPT_MAX = 32_768
export const CRAGGEMINI_REPLACEMENT_RULES_MAX = 64
export const CRAGGEMINI_REPLACEMENT_ID_MAX = 64
export const CRAGGEMINI_REPLACEMENT_PATTERN_MAX = 512
export const CRAGGEMINI_REPLACEMENT_VALUE_MAX = 2048
export const CRAGGEMINI_REPLACEMENT_NOTE_MAX = 256
export const CRAGGEMINI_REPLACEMENT_OUTPUT_MAX_CHARS = 256 * 1024

export const PREVIEW_SAMPLE_USER_MESSAGE =
  '请按照系统约定分析以下内容，并输出简明结论。'

const ALLOWED_FLAGS = new Set(['g', 'i', 'm', 's', 'u'])
const SCOPE_SYSTEM_ALIASES = new Set(['system', 'prompt', '提示词', '系统'])
const SCOPE_ALL_ALIASES = new Set(['all', 'global', '全部', '全局'])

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

export function cragGeminiInboundSystemPlacementFromCompat(
  compat: Compat | undefined
): CragGeminiInboundSystemPlacement {
  const raw = String(compat?.craggemini_inbound_system_placement ?? '')
    .trim()
    .toLowerCase()
  if (
    raw === 'user_attachment' ||
    raw === 'user-attachment' ||
    raw === 'attachment'
  ) {
    return 'user_attachment'
  }
  if (raw === 'strip' || raw === 'remove' || raw === 'drop' || raw === 'none') {
    return 'strip'
  }
  if (raw === 'system') {
    return 'system'
  }
  // Backward-compatible fallback for legacy #2941 `craggemini_inbound_system_mode`
  const legacyMode = String(compat?.craggemini_inbound_system_mode ?? '')
    .trim()
    .toLowerCase()
  if (legacyMode === 'strict_pure') {
    return 'strip'
  }
  return 'system'
}

export function normalizeCragGeminiReplacementScope(
  raw: unknown
): CragGeminiReplacementScope {
  const value = String(raw ?? '')
    .trim()
    .toLowerCase()
  if (SCOPE_ALL_ALIASES.has(value)) return 'all'
  return 'system'
}

export function defaultCragGeminiReplacementFlags(
  mode: CragGeminiReplacementMode
): string {
  return mode === 'literal' ? 'g' : 'gi'
}

export function normalizeCragGeminiReplacementFlags(
  raw: unknown,
  mode: CragGeminiReplacementMode
): string {
  if (typeof raw !== 'string') {
    return defaultCragGeminiReplacementFlags(mode)
  }
  const seen = new Set<string>()
  let out = ''
  for (const ch of raw) {
    if (ALLOWED_FLAGS.has(ch) && !seen.has(ch)) {
      seen.add(ch)
      out += ch
    }
  }
  return out.includes('g') ? out : `g${out}`
}

export function normalizeCragGeminiReplacementMode(
  raw: unknown,
  isRegex?: unknown
): CragGeminiReplacementMode {
  const value = String(raw ?? '')
    .trim()
    .toLowerCase()
  if (value === 'regex') return 'regex'
  if (value === 'wildcard') return 'wildcard'
  if (value === 'literal') return 'literal'
  if (isRegex === true) return 'regex'
  return 'literal'
}

export function nextCragGeminiReplacementRuleId(
  existingIds: Iterable<string> = []
): string {
  const used = new Set(existingIds)
  let seq = 1
  while (used.has(`rule-${seq}`)) {
    seq += 1
  }
  return `rule-${seq}`
}

export function createBlankCragGeminiReplacementRule(
  existingIds: Iterable<string> = []
): CragGeminiReplacementRule {
  return {
    id: nextCragGeminiReplacementRuleId(existingIds),
    enabled: true,
    scope: 'system',
    mode: 'literal',
    pattern: '',
    flags: 'g',
    replacement: '',
  }
}

export function cragGeminiReplacementRulesEnabledFromCompat(
  compat: Compat | undefined
): boolean {
  if (typeof compat?.craggemini_replacement_rules_enabled === 'boolean') {
    return compat.craggemini_replacement_rules_enabled
  }
  const legacyMode = String(compat?.craggemini_inbound_system_mode ?? '')
    .trim()
    .toLowerCase()
  if (legacyMode === 'keyword_replace') {
    return cragGeminiReplacementRulesFromCompat(compat).length > 0
  }
  return false
}

export function cragGeminiReplacementRulesFromCompat(
  compat: Compat | undefined
): CragGeminiReplacementRule[] {
  const raw = compat?.craggemini_replacement_rules
  if (Array.isArray(raw)) {
    const usedIds = new Set<string>()
    const out: CragGeminiReplacementRule[] = []
    for (const item of raw) {
      if (!item || typeof item !== 'object' || Array.isArray(item)) continue
      const rec = item as Record<string, unknown>
      const mode = normalizeCragGeminiReplacementMode(rec.mode, rec.is_regex)
      const rawId = typeof rec.id === 'string' ? rec.id.trim() : ''
      const id =
        rawId &&
        rawId.length <= CRAGGEMINI_REPLACEMENT_ID_MAX &&
        !usedIds.has(rawId)
          ? rawId
          : nextCragGeminiReplacementRuleId(usedIds)
      usedIds.add(id)
      const note =
        typeof rec.note === 'string' && rec.note.length > 0
          ? rec.note
          : undefined
      out.push({
        id,
        enabled: rec.enabled !== false,
        scope: normalizeCragGeminiReplacementScope(rec.scope),
        mode,
        pattern: typeof rec.pattern === 'string' ? rec.pattern : '',
        flags:
          typeof rec.flags === 'string'
            ? rec.flags
            : defaultCragGeminiReplacementFlags(mode),
        replacement: typeof rec.replacement === 'string' ? rec.replacement : '',
        ...(note !== undefined ? { note } : {}),
      })
    }
    return out
  }

  // Backward-compatible fallback for legacy #2941 `craggemini_system_prompt_rules`
  const legacy = compat?.craggemini_system_prompt_rules
  if (!Array.isArray(legacy) || legacy.length === 0) return []
  const usedIds = new Set<string>()
  const out: CragGeminiReplacementRule[] = []
  for (const item of legacy) {
    if (!item || typeof item !== 'object' || Array.isArray(item)) continue
    const rec = item as Record<string, unknown>
    const pattern = typeof rec.pattern === 'string' ? rec.pattern : ''
    if (!pattern) continue
    const mode: CragGeminiReplacementMode =
      rec.match_type === 'regex' ? 'regex' : 'literal'
    const action = rec.action === 'replace' ? 'replace' : 'remove'
    const flags = rec.case_sensitive === true ? 'g' : 'gi'
    const rawId = typeof rec.id === 'string' ? rec.id.trim() : ''
    const id =
      rawId &&
      rawId.length <= CRAGGEMINI_REPLACEMENT_ID_MAX &&
      !usedIds.has(rawId)
        ? rawId
        : nextCragGeminiReplacementRuleId(usedIds)
    usedIds.add(id)
    out.push({
      id,
      enabled: rec.enabled !== false,
      scope: 'system',
      mode,
      pattern,
      flags,
      replacement:
        action === 'remove'
          ? ''
          : typeof rec.replacement === 'string'
            ? rec.replacement
            : '',
    })
  }
  return out
}

function escapeRegexLiteral(text: string): string {
  return text.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')
}

function compileWildcardPattern(pattern: string): string {
  return pattern
    .replace(/\*+/g, '*')
    .split('*')
    .map((segment) => escapeRegexLiteral(segment))
    .join('[^\\r\\n]*')
}

function readQuantifierInfo(
  pattern: string,
  index: number
): { end: number; repeating: boolean; possessive: boolean } | null {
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
      match[2] === undefined
        ? min
        : match[2] === ''
          ? Number.POSITIVE_INFINITY
          : Number.parseInt(match[2], 10)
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

function validateSafeRegex(pattern: string, flags: string): string | null {
  let inClass = false
  let classStart = -1
  let escaped = false
  let unboundedWildcards = 0
  const stack: Array<{ hasQuantifier: boolean; hasAlternation: boolean }> = [
    { hasQuantifier: false, hasAlternation: false },
  ]

  for (let i = 0; i < pattern.length; i += 1) {
    const ch = pattern[i]
    if (escaped) {
      if (!inClass) {
        if (ch >= '1' && ch <= '9') {
          return `不支持反向引用 \\${ch}（安全防护）`
        }
        if (ch === 'k' && pattern[i + 1] === '<') {
          return '不支持命名反向引用 \\k<...>（安全防护）'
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
          if (q.possessive) return '不支持占有量词'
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
          return '不支持环视或原子组语法（安全防护）'
        }
        if (next === '<') {
          if (pattern[i + 3] === '=' || pattern[i + 3] === '!') {
            return '不支持后行断言语法（安全防护）'
          }
          return '不支持命名捕获组 (?<...>)（RE2 兼容防护，请使用普通捕获组 (...)）'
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
        return '存在未匹配的右括号'
      }
      const group = stack.pop()!
      const parent = stack[stack.length - 1]
      const q = readQuantifierInfo(pattern, i + 1)
      if (q) {
        if (q.possessive) return '不支持占有量词'
        if (q.repeating && group.hasQuantifier) {
          return '存在嵌套重复量词，可能触发回溯风险'
        }
        if (q.repeating && group.hasAlternation) {
          return '存在带重复量词的分支分组，可能触发回溯风险'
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
        if (q.possessive) return '不支持占有量词'
        if (q.repeating) {
          stack[stack.length - 1].hasQuantifier = true
          unboundedWildcards += 1
          if (unboundedWildcards > 1) {
            return '包含多个重复通配符 .* / .+，可能触发回溯风险'
          }
        }
        i = q.end - 1
      }
      continue
    }
    const q = readQuantifierInfo(pattern, i)
    if (q) {
      if (q.possessive) return '不支持占有量词'
      if (q.repeating) stack[stack.length - 1].hasQuantifier = true
      i = q.end - 1
    }
  }

  let re: RegExp
  try {
    re = new RegExp(pattern, flags.replace(/g/g, ''))
  } catch (err) {
    const msg = err instanceof Error ? err.message : String(err)
    return `正则表达式语法无效：${msg}`
  }

  if (re.test('')) {
    return '正则表达式不能匹配空字符串'
  }
  return null
}

export function validateCragGeminiReplacementRule(
  rule: Partial<CragGeminiReplacementRule> | unknown
): string | null {
  if (!rule || typeof rule !== 'object' || Array.isArray(rule)) {
    return '规则格式无效'
  }
  const rec = rule as Record<string, unknown>
  if (rec.id !== undefined) {
    if (typeof rec.id !== 'string') {
      return '规则 ID 必须是字符串'
    }
    if (rec.id.trim().length > CRAGGEMINI_REPLACEMENT_ID_MAX) {
      return `规则 ID 超过 ${CRAGGEMINI_REPLACEMENT_ID_MAX} 字符`
    }
  }
  if (rec.enabled !== undefined && typeof rec.enabled !== 'boolean') {
    return '启用状态必须是布尔值'
  }
  if (rec.scope !== undefined && rec.scope !== '') {
    if (typeof rec.scope !== 'string') {
      return '作用范围必须是 system 或 all'
    }
    const rawScope = rec.scope.trim().toLowerCase()
    if (
      !SCOPE_SYSTEM_ALIASES.has(rawScope) &&
      !SCOPE_ALL_ALIASES.has(rawScope)
    ) {
      return '作用范围必须是 system 或 all'
    }
  }
  if (rec.mode !== undefined && rec.mode !== '') {
    if (typeof rec.mode !== 'string') {
      return '匹配模式必须是 literal / wildcard / regex'
    }
    const rawMode = rec.mode.trim().toLowerCase()
    if (
      rawMode !== 'literal' &&
      rawMode !== 'wildcard' &&
      rawMode !== 'regex'
    ) {
      return '匹配模式必须是 literal / wildcard / regex'
    }
  }
  if (typeof rec.pattern !== 'string' || rec.pattern.length === 0) {
    return '匹配表达式不能为空'
  }
  if (rec.pattern.length > CRAGGEMINI_REPLACEMENT_PATTERN_MAX) {
    return `匹配表达式超过 ${CRAGGEMINI_REPLACEMENT_PATTERN_MAX} 字符`
  }
  const replacement = rec.replacement ?? ''
  if (typeof replacement !== 'string') {
    return '替换内容必须是字符串'
  }
  if (replacement.length > CRAGGEMINI_REPLACEMENT_VALUE_MAX) {
    return `替换内容超过 ${CRAGGEMINI_REPLACEMENT_VALUE_MAX} 字符`
  }
  if (rec.note !== undefined) {
    if (typeof rec.note !== 'string') {
      return '备注必须是字符串'
    }
    if (rec.note.length > CRAGGEMINI_REPLACEMENT_NOTE_MAX) {
      return `备注超过 ${CRAGGEMINI_REPLACEMENT_NOTE_MAX} 字符`
    }
  }
  if (rec.flags !== undefined) {
    if (typeof rec.flags !== 'string') {
      return '标志位必须是字符串'
    }
    const seen = new Set<string>()
    for (const ch of rec.flags) {
      if (!ALLOWED_FLAGS.has(ch) || seen.has(ch)) {
        return '标志位仅允许不重复的 g / i / m / s / u'
      }
      seen.add(ch)
    }
  }

  const mode = normalizeCragGeminiReplacementMode(rec.mode)
  const flags = normalizeCragGeminiReplacementFlags(rec.flags, mode)

  if (mode === 'regex') {
    return validateSafeRegex(rec.pattern, flags)
  }
  if (mode === 'wildcard') {
    const compiled = compileWildcardPattern(rec.pattern)
    try {
      const re = new RegExp(compiled, flags.replace(/g/g, ''))
      if (re.test('')) {
        return '通配符表达式不能匹配空字符串'
      }
    } catch {
      return '通配符表达式无效'
    }
  }
  return null
}

export function parseReplacementRulesJson(
  rawText: string,
  existingIds: Iterable<string> = []
):
  | { ok: true; rules: CragGeminiReplacementRule[] }
  | { ok: false; error: string } {
  const trimmed = rawText.trim()
  if (!trimmed) {
    return { ok: false, error: '请输入要导入的 JSON 内容' }
  }

  let parsed: unknown
  try {
    parsed = JSON.parse(trimmed)
  } catch (err) {
    const msg = err instanceof Error ? err.message : String(err)
    return { ok: false, error: `JSON 解析失败：${msg}` }
  }

  let rawList: unknown
  if (Array.isArray(parsed)) {
    rawList = parsed
  } else if (parsed && typeof parsed === 'object') {
    const obj = parsed as Record<string, unknown>
    if (Array.isArray(obj.rules)) {
      rawList = obj.rules
    } else if (Array.isArray(obj.craggemini_replacement_rules)) {
      rawList = obj.craggemini_replacement_rules
    } else {
      return {
        ok: false,
        error: 'JSON 根节点须为规则数组，或包含 rules 数组的对象',
      }
    }
  } else {
    return {
      ok: false,
      error: 'JSON 根节点须为规则数组，或包含 rules 数组的对象',
    }
  }

  const list = rawList as unknown[]
  if (list.length === 0) {
    return { ok: false, error: '导入的规则列表不能为空' }
  }
  if (list.length > CRAGGEMINI_REPLACEMENT_RULES_MAX) {
    return {
      ok: false,
      error: `最多允许 ${CRAGGEMINI_REPLACEMENT_RULES_MAX} 条替换规则`,
    }
  }

  const usedIds = new Set<string>(existingIds)
  const rules: CragGeminiReplacementRule[] = []

  for (let i = 0; i < list.length; i += 1) {
    const item = list[i]
    if (!item || typeof item !== 'object' || Array.isArray(item)) {
      return { ok: false, error: `第 ${i + 1} 条规则不是有效对象` }
    }
    const rec = item as Record<string, unknown>

    if (rec.scope !== undefined && rec.scope !== '') {
      const normalizedScopeRaw = String(rec.scope).trim().toLowerCase()
      if (
        !SCOPE_SYSTEM_ALIASES.has(normalizedScopeRaw) &&
        !SCOPE_ALL_ALIASES.has(normalizedScopeRaw)
      ) {
        return {
          ok: false,
          error: `第 ${i + 1} 条规则的 scope 无效（支持 system/提示词 或 all/全部）`,
        }
      }
    }

    if (rec.mode !== undefined && rec.mode !== '') {
      const m = String(rec.mode).trim().toLowerCase()
      if (m !== 'literal' && m !== 'wildcard' && m !== 'regex') {
        return {
          ok: false,
          error: `第 ${i + 1} 条规则的 mode 无效（支持 literal / wildcard / regex）`,
        }
      }
    }

    const mode = normalizeCragGeminiReplacementMode(rec.mode, rec.is_regex)
    const pattern =
      typeof rec.pattern === 'string'
        ? rec.pattern
        : typeof rec.find === 'string'
          ? rec.find
          : ''
    const replacement =
      typeof rec.replacement === 'string'
        ? rec.replacement
        : typeof rec.replace === 'string'
          ? rec.replace
          : ''
    const rawFlags =
      typeof rec.flags === 'string'
        ? rec.flags
        : defaultCragGeminiReplacementFlags(mode)

    const rawId = typeof rec.id === 'string' ? rec.id.trim() : ''
    const id =
      rawId &&
      rawId.length <= CRAGGEMINI_REPLACEMENT_ID_MAX &&
      !usedIds.has(rawId)
        ? rawId
        : nextCragGeminiReplacementRuleId(usedIds)
    usedIds.add(id)

    const candidate: CragGeminiReplacementRule = {
      id,
      enabled: rec.enabled !== false,
      scope: normalizeCragGeminiReplacementScope(rec.scope),
      mode,
      pattern,
      flags: rawFlags,
      replacement,
      ...(typeof rec.note === 'string' && rec.note.length > 0
        ? { note: rec.note }
        : {}),
    }

    const err = validateCragGeminiReplacementRule(candidate)
    if (err) {
      return { ok: false, error: `第 ${i + 1} 条规则无效：${err}` }
    }

    candidate.flags = normalizeCragGeminiReplacementFlags(candidate.flags, mode)
    rules.push(candidate)
  }

  return { ok: true, rules }
}

export function mergeImportedReplacementRules(
  existing: readonly CragGeminiReplacementRule[],
  rawText: string,
  importMode: 'append' | 'overwrite'
):
  | {
      ok: true
      rules: CragGeminiReplacementRule[]
      importedCount: number
    }
  | { ok: false; error: string } {
  const existingIds =
    importMode === 'append' ? existing.map((rule) => rule.id) : []
  const parsed = parseReplacementRulesJson(rawText, existingIds)
  if (!parsed.ok) return parsed

  if (importMode === 'overwrite') {
    return {
      ok: true,
      rules: parsed.rules,
      importedCount: parsed.rules.length,
    }
  }

  if (
    existing.length + parsed.rules.length >
    CRAGGEMINI_REPLACEMENT_RULES_MAX
  ) {
    return {
      ok: false,
      error: `追加后将超过 ${CRAGGEMINI_REPLACEMENT_RULES_MAX} 条规则上限（当前 ${existing.length} 条，待导入 ${parsed.rules.length} 条）`,
    }
  }

  return {
    ok: true,
    rules: [...existing, ...parsed.rules],
    importedCount: parsed.rules.length,
  }
}

const UTF8_ENCODER = new TextEncoder()

function expandRegexReplacementPreview(
  template: string,
  match: string,
  args: unknown[]
): string {
  if (!template || !template.includes('$')) return template
  const hasNamedGroups =
    args.length > 0 &&
    typeof args[args.length - 1] === 'object' &&
    args[args.length - 1] !== null
  const captureCount = Math.max(0, args.length - (hasNamedGroups ? 3 : 2))

  let out = ''
  for (let i = 0; i < template.length;) {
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
        if (
          i + 2 < template.length &&
          template[i + 2] >= '0' &&
          template[i + 2] <= '9'
        ) {
          const twoDigit = Number.parseInt(template.slice(i + 1, i + 3), 10)
          if (twoDigit >= 1 && twoDigit <= captureCount) {
            out += String(args[twoDigit - 1] ?? '')
            i += 3
            continue
          }
        }
        const oneDigit = Number.parseInt(next, 10)
        if (oneDigit >= 1 && oneDigit <= captureCount) {
          out += String(args[oneDigit - 1] ?? '')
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

export function applyCragGeminiReplacementRulesPreview(
  text: string,
  rules: readonly CragGeminiReplacementRule[],
  targetScope: CragGeminiReplacementScope
): string {
  if (!text || rules.length === 0) return text
  let current = text

  for (const rule of rules) {
    if (!rule.enabled) continue
    if (targetScope === 'all' && rule.scope !== 'all') continue
    if (validateCragGeminiReplacementRule(rule)) continue

    const flags = normalizeCragGeminiReplacementFlags(rule.flags, rule.mode)
    let next = current

    try {
      if (rule.mode === 'literal') {
        const execFlags = flags.includes('i') ? 'gi' : 'g'
        const re = new RegExp(escapeRegexLiteral(rule.pattern), execFlags)
        next = current.replace(re, () => rule.replacement)
      } else if (rule.mode === 'wildcard') {
        const re = new RegExp(compileWildcardPattern(rule.pattern), flags)
        next = current.replace(re, () => rule.replacement)
      } else {
        const re = new RegExp(rule.pattern, flags)
        next = current.replace(re, (match, ...args) =>
          expandRegexReplacementPreview(rule.replacement, match, args)
        )
      }
    } catch {
      continue
    }

    if (
      next.length > current.length &&
      UTF8_ENCODER.encode(next).length > CRAGGEMINI_REPLACEMENT_OUTPUT_MAX_CHARS
    ) {
      continue
    }
    current = next
  }

  return current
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

  const rawRules = compat?.craggemini_replacement_rules
  if (rawRules !== undefined) {
    if (!Array.isArray(rawRules)) {
      return 'Google 替换规则配置格式无效'
    }
    if (rawRules.length > CRAGGEMINI_REPLACEMENT_RULES_MAX) {
      return `Google 替换规则数量超过 ${CRAGGEMINI_REPLACEMENT_RULES_MAX} 条上限`
    }
    for (let i = 0; i < rawRules.length; i += 1) {
      const err = validateCragGeminiReplacementRule(rawRules[i])
      if (err) {
        return `第 ${i + 1} 条 Google 替换规则无效：${err}`
      }
    }
  }

  return null
}

export function buildGoogleRawJsonPayload(
  mode: CragGeminiPersona,
  globalPrompt: string,
  withCaller: boolean,
  inboundSystemPlacement: CragGeminiInboundSystemPlacement = 'system',
  replacementOptions?: {
    enabled: boolean
    rules: readonly CragGeminiReplacementRule[]
  }
) {
  const rulesEnabled = replacementOptions?.enabled === true
  const rules = replacementOptions?.rules ?? []
  const activeRules = rulesEnabled
    ? rules.filter(
        (rule) => rule.enabled && !validateCragGeminiReplacementRule(rule)
      )
    : []

  const effectiveGlobalPrompt = activeRules.length
    ? applyCragGeminiReplacementRulesPreview(
        globalPrompt,
        activeRules,
        'system'
      )
    : globalPrompt
  const effectiveCallerSystem = activeRules.length
    ? applyCragGeminiReplacementRulesPreview(
        PREVIEW_CALLER_SYSTEM,
        activeRules,
        'system'
      )
    : PREVIEW_CALLER_SYSTEM
  const trimmedGlobal = effectiveGlobalPrompt.trim()
  const hasAllScopeRules = activeRules.some((rule) => rule.scope === 'all')

  return {
    provider: 'google',
    mode,
    inbound_system_placement: inboundSystemPlacement,
    system_prompt: {
      official_base:
        mode === 'official_full'
          ? '<Google 官方系统提示词与工作区规则（锁定原样）>'
          : null,
      ...(trimmedGlobal ? { global_prompt: effectiveGlobalPrompt } : {}),
      ...(withCaller && inboundSystemPlacement === 'system'
        ? { caller_system: effectiveCallerSystem }
        : {}),
    },
    ...(withCaller && inboundSystemPlacement === 'user_attachment'
      ? {
          user_attachment: `<attached_system_prompt>\n${effectiveCallerSystem}\n</attached_system_prompt>`,
        }
      : {}),
    ...(replacementOptions && (rulesEnabled || rules.length > 0)
      ? {
          replacement_rules: {
            enabled: rulesEnabled,
            count: rules.length,
            active_count: activeRules.length,
            rules: rules.map((rule) => ({
              id: rule.id,
              enabled: rule.enabled,
              scope: rule.scope,
              mode: rule.mode,
              pattern: rule.pattern,
              flags: rule.flags,
              replacement: rule.replacement,
              ...(rule.note ? { note: rule.note } : {}),
            })),
          },
          ...(hasAllScopeRules
            ? {
                sample_user_message: applyCragGeminiReplacementRulesPreview(
                  PREVIEW_SAMPLE_USER_MESSAGE,
                  activeRules,
                  'all'
                ),
              }
            : {}),
        }
      : {}),
  }
}
