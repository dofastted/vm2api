/**
 * Opt-in Gemini-only tool description text replacement rules and read-only preview (#1784).
 *
 * Scope boundary:
 * - Operates strictly on tool `description` text; never alters tool `name`,
 *   parameter schemas (`input_schema` / `parameters` / `parametersJsonSchema`),
 *   `call_id`, `system` prompts, or conversation messages.
 * - Applies only to Gemini environments and defaults to disabled (`enabled: false`)
 *   at both the top-level switch and per-rule toggle.
 * - Enforces strict static ReDoS validation plus runtime step/output/time budgets
 *   so untrusted or pathological patterns cannot stall the event loop.
 */
import vm from 'node:vm'

export const GEMINI_TOOL_DESCRIPTION_RULE_MODES = Object.freeze(['literal', 'regex'])
export const GEMINI_TOOL_DESCRIPTION_EXECUTION_ORDER = 'after_system_policy_tool_descriptions_only'

export const GEMINI_TOOL_DESCRIPTION_RULE_LIMITS = Object.freeze({
  maxRules: 32,
  maxIdLength: 64,
  maxPatternLength: 256,
  maxReplacementLength: 1024,
  maxScopeItems: 64,
  maxScopeItemLength: 128,
  maxPreviewTools: 256,
  maxDescriptionBytes: 32 * 1024,
  maxTotalInputBytes: 256 * 1024,
  maxOutputDescriptionBytes: 64 * 1024,
  maxMatchesPerRulePerTool: 256,
  defaultBudgetMs: 50,
})

export const DEFAULT_GEMINI_TOOL_DESCRIPTION_RULES = Object.freeze({
  enabled: false,
  rules: Object.freeze([]),
})

const RULE_ID_RE = /^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$/
const ALLOWED_REGEX_FLAGS = new Set(['g', 'i', 'm', 'u'])
const ALLOWED_LITERAL_FLAGS = new Set(['i'])
const ERROR_CODE = 'invalid_gemini_tool_description_rules'

function typedError(message, code = ERROR_CODE) {
  const error = new TypeError(message)
  error.code = code
  return error
}

function asObject(raw) {
  return raw && typeof raw === 'object' && !Array.isArray(raw) ? raw : null
}

function byteLength(text) {
  return Buffer.byteLength(String(text ?? ''), 'utf8')
}

function normalizeScopeList(raw) {
  if (!Array.isArray(raw)) return []
  const seen = new Set()
  const out = []
  for (const item of raw) {
    if (typeof item !== 'string') continue
    const trimmed = item.trim()
    if (!trimmed || seen.has(trimmed)) continue
    seen.add(trimmed)
    out.push(trimmed)
    if (out.length >= GEMINI_TOOL_DESCRIPTION_RULE_LIMITS.maxScopeItems) break
  }
  return out
}

function validateScopeList(raw, path) {
  if (raw === undefined) return
  if (!Array.isArray(raw)) {
    throw typedError(`${path} 必须是字符串数组`)
  }
  if (raw.length > GEMINI_TOOL_DESCRIPTION_RULE_LIMITS.maxScopeItems) {
    throw typedError(`${path} 最多允许 ${GEMINI_TOOL_DESCRIPTION_RULE_LIMITS.maxScopeItems} 项`)
  }
  for (let i = 0; i < raw.length; i += 1) {
    const item = raw[i]
    if (typeof item !== 'string' || !item.trim()) {
      throw typedError(`${path}[${i}] 必须是非空字符串`)
    }
    if (item.trim().length > GEMINI_TOOL_DESCRIPTION_RULE_LIMITS.maxScopeItemLength) {
      throw typedError(`${path}[${i}] 长度不能超过 ${GEMINI_TOOL_DESCRIPTION_RULE_LIMITS.maxScopeItemLength} 字符`)
    }
  }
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
 * Static ReDoS safety check for rule regular expressions:
 * rejects lookarounds, backreferences, atomic/conditional groups, possessive
 * quantifiers, nested repeating quantifiers (e.g. `(a+)+`), quantified
 * alternations (e.g. `(a|aa)+`), and repeated unbounded wildcards (`.*.*`).
 */
export function assertSafeToolDescriptionRegex(
  pattern,
  flags = 'g',
  path = 'pattern',
  { maxPatternLength = GEMINI_TOOL_DESCRIPTION_RULE_LIMITS.maxPatternLength } = {},
) {
  if (typeof pattern !== 'string' || !pattern) {
    throw typedError(`${path} 必须是非空字符串`)
  }
  if (pattern.length > maxPatternLength) {
    throw typedError(`${path} 长度不能超过 ${maxPatternLength} 字符`)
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
          throw typedError(`${path} 不允许反向引用 \\${ch}（ReDoS 防护）`)
        }
        if (ch === 'k' && pattern[i + 1] === '<') {
          throw typedError(`${path} 不允许命名反向引用 \\k<...>（ReDoS 防护）`)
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
          if (q.possessive) throw typedError(`${path} 不支持占有量词`)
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
          throw typedError(`${path} 不允许环视/原子组语法（ReDoS 防护）`)
        }
        if (next === '<' && (pattern[i + 3] === '=' || pattern[i + 3] === '!')) {
          throw typedError(`${path} 不允许后行断言语法（ReDoS 防护）`)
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
        throw typedError(`${path} 存在未匹配的右括号`)
      }
      const group = stack.pop()
      const parent = stack[stack.length - 1]
      const q = readQuantifierInfo(pattern, i + 1)
      if (q) {
        if (q.possessive) throw typedError(`${path} 不支持占有量词`)
        if (q.repeating && group.hasQuantifier) {
          throw typedError(`${path} 存在嵌套量词，可能触发 ReDoS`)
        }
        if (q.repeating && group.hasAlternation) {
          throw typedError(`${path} 存在带重复量词的分支分组，可能触发 ReDoS`)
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
        if (q.possessive) throw typedError(`${path} 不支持占有量词`)
        if (q.repeating) {
          stack[stack.length - 1].hasQuantifier = true
          unboundedWildcards += 1
          if (unboundedWildcards > 1) {
            throw typedError(`${path} 包含多个重复通配符 .* / .+，可能触发二次方回溯`)
          }
        }
        i = q.end - 1
      }
      continue
    }
    const q = readQuantifierInfo(pattern, i)
    if (q) {
      if (q.possessive) throw typedError(`${path} 不支持占有量词`)
      if (q.repeating) stack[stack.length - 1].hasQuantifier = true
      i = q.end - 1
    }
  }

  try {
    return new RegExp(pattern, flags)
  } catch (err) {
    throw typedError(`${path} 不是合法的正则表达式: ${err.message}`)
  }
}

function validateFlags(flags, mode, path) {
  if (flags === undefined) return mode === 'regex' ? 'g' : ''
  if (typeof flags !== 'string') {
    throw typedError(`${path} 必须是字符串`)
  }
  const allowed = mode === 'regex' ? ALLOWED_REGEX_FLAGS : ALLOWED_LITERAL_FLAGS
  const seen = new Set()
  for (const ch of flags) {
    if (!allowed.has(ch) || seen.has(ch)) {
      throw typedError(
        mode === 'regex' ? `${path} 仅允许不重复的 g/i/m/u 标志` : `${path} 在 literal 模式下仅允许空字符串或 i`,
      )
    }
    seen.add(ch)
  }
  return flags
}

function normalizeFlags(flags, mode) {
  if (typeof flags !== 'string') return mode === 'regex' ? 'g' : ''
  const allowed = mode === 'regex' ? ALLOWED_REGEX_FLAGS : ALLOWED_LITERAL_FLAGS
  const seen = new Set()
  let out = ''
  for (const ch of flags) {
    if (allowed.has(ch) && !seen.has(ch)) {
      seen.add(ch)
      out += ch
    }
  }
  return mode === 'regex' ? (out.includes('g') ? out : `g${out}`) : out
}

/** Strict validation for `gemini.tool_description_rules` (routing PATCH and preview). */
export function validateGeminiToolDescriptionRulesPatch(raw, pathPrefix = 'gemini.tool_description_rules') {
  if (raw === undefined) return
  const cfg = asObject(raw)
  if (!cfg) throw typedError(`${pathPrefix} 必须是对象`)
  if (Object.hasOwn(cfg, 'enabled') && cfg.enabled !== undefined && typeof cfg.enabled !== 'boolean') {
    throw typedError(`${pathPrefix}.enabled 必须是布尔值`)
  }
  if (!Object.hasOwn(cfg, 'rules') || cfg.rules === undefined) return
  if (!Array.isArray(cfg.rules)) {
    throw typedError(`${pathPrefix}.rules 必须是数组`)
  }
  if (cfg.rules.length > GEMINI_TOOL_DESCRIPTION_RULE_LIMITS.maxRules) {
    throw typedError(`${pathPrefix}.rules 最多允许 ${GEMINI_TOOL_DESCRIPTION_RULE_LIMITS.maxRules} 条规则`)
  }
  const seenIds = new Set()
  for (let i = 0; i < cfg.rules.length; i += 1) {
    const rule = asObject(cfg.rules[i])
    const rPath = `${pathPrefix}.rules[${i}]`
    if (!rule) throw typedError(`${rPath} 必须是对象`)
    const id = typeof rule.id === 'string' ? rule.id.trim() : ''
    if (!id || !RULE_ID_RE.test(id)) {
      throw typedError(`${rPath}.id 必须是 1-${GEMINI_TOOL_DESCRIPTION_RULE_LIMITS.maxIdLength} 位字母数字及 ._- 标识`)
    }
    if (seenIds.has(id)) {
      throw typedError(`${rPath}.id "${id}" 重复`)
    }
    seenIds.add(id)

    if (Object.hasOwn(rule, 'enabled') && rule.enabled !== undefined && typeof rule.enabled !== 'boolean') {
      throw typedError(`${rPath}.enabled 必须是布尔值`)
    }
    const mode = rule.mode === undefined ? 'literal' : rule.mode
    if (typeof mode !== 'string' || !GEMINI_TOOL_DESCRIPTION_RULE_MODES.includes(mode)) {
      throw typedError(`${rPath}.mode 必须是 literal 或 regex`)
    }
    if (typeof rule.pattern !== 'string' || !rule.pattern) {
      throw typedError(`${rPath}.pattern 必须是非空字符串`)
    }
    if (rule.pattern.length > GEMINI_TOOL_DESCRIPTION_RULE_LIMITS.maxPatternLength) {
      throw typedError(`${rPath}.pattern 长度不能超过 ${GEMINI_TOOL_DESCRIPTION_RULE_LIMITS.maxPatternLength} 字符`)
    }
    const flags = validateFlags(rule.flags, mode, `${rPath}.flags`)
    if (mode === 'regex') {
      assertSafeToolDescriptionRegex(rule.pattern, normalizeFlags(flags, 'regex'), `${rPath}.pattern`)
    }
    if (typeof rule.replacement !== 'string') {
      throw typedError(`${rPath}.replacement 必须是字符串`)
    }
    if (rule.replacement.length > GEMINI_TOOL_DESCRIPTION_RULE_LIMITS.maxReplacementLength) {
      throw typedError(
        `${rPath}.replacement 长度不能超过 ${GEMINI_TOOL_DESCRIPTION_RULE_LIMITS.maxReplacementLength} 字符`,
      )
    }
    if (Object.hasOwn(rule, 'scope') && rule.scope !== undefined) {
      const scope = asObject(rule.scope)
      if (!scope) throw typedError(`${rPath}.scope 必须是对象`)
      validateScopeList(scope.env_ids, `${rPath}.scope.env_ids`)
      validateScopeList(scope.tool_names, `${rPath}.scope.tool_names`)
    }
  }
}

export function normalizeGeminiToolDescriptionRules(raw = {}) {
  const src = asObject(raw) || {}
  const enabled = src.enabled === true
  const rawRules = Array.isArray(src.rules) ? src.rules : []
  const seenIds = new Set()
  const rules = []
  for (const item of rawRules) {
    if (rules.length >= GEMINI_TOOL_DESCRIPTION_RULE_LIMITS.maxRules) break
    const rule = asObject(item)
    if (!rule) continue
    const id = typeof rule.id === 'string' ? rule.id.trim() : ''
    if (!id || !RULE_ID_RE.test(id) || seenIds.has(id)) continue
    const mode = rule.mode === 'regex' ? 'regex' : 'literal'
    if (typeof rule.pattern !== 'string' || !rule.pattern) continue
    if (rule.pattern.length > GEMINI_TOOL_DESCRIPTION_RULE_LIMITS.maxPatternLength) continue
    if (typeof rule.replacement !== 'string') continue
    if (rule.replacement.length > GEMINI_TOOL_DESCRIPTION_RULE_LIMITS.maxReplacementLength) continue
    const flags = normalizeFlags(rule.flags, mode)
    if (mode === 'regex') {
      try {
        assertSafeToolDescriptionRegex(rule.pattern, flags)
      } catch {
        continue
      }
    }
    seenIds.add(id)
    const rawScope = asObject(rule.scope) || {}
    rules.push({
      id,
      enabled: rule.enabled === true,
      mode,
      pattern: rule.pattern,
      flags,
      replacement: rule.replacement,
      scope: {
        env_ids: normalizeScopeList(rawScope.env_ids),
        tool_names: normalizeScopeList(rawScope.tool_names),
      },
    })
  }
  return { enabled, rules }
}

export function mergeGeminiToolDescriptionRules(previous = {}, patch = {}) {
  const base = normalizeGeminiToolDescriptionRules(previous)
  const p = asObject(patch)
  if (!p) return base
  return normalizeGeminiToolDescriptionRules({
    enabled: p.enabled !== undefined ? p.enabled : base.enabled,
    rules: p.rules !== undefined ? p.rules : base.rules,
  })
}

function ruleMatchesScope(rule, { environmentId, toolName }) {
  const envIds = rule.scope?.env_ids || []
  if (envIds.length > 0) {
    if (!environmentId || !envIds.includes(environmentId)) return false
  }
  const toolNames = rule.scope?.tool_names || []
  if (toolNames.length > 0) {
    if (!toolName || !toolNames.includes(toolName)) return false
  }
  return true
}

function escapeLiteralRegex(needle) {
  return needle.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')
}

function applyLiteralRule(text, rule, { deadlineMs, now }) {
  const needle = rule.pattern
  const caseInsensitive = rule.flags.includes('i')
  const replacement = rule.replacement
  const maxBytes = GEMINI_TOOL_DESCRIPTION_RULE_LIMITS.maxOutputDescriptionBytes
  const maxMatches = GEMINI_TOOL_DESCRIPTION_RULE_LIMITS.maxMatchesPerRulePerTool
  const ciRegex = caseInsensitive ? new RegExp(escapeLiteralRegex(needle), 'gi') : null

  let cursor = 0
  let matchCount = 0
  let budgetExceeded = false
  let parts = null
  let outBytes = 0

  while (cursor <= text.length) {
    if (now() > deadlineMs) {
      budgetExceeded = true
      break
    }
    let hit = -1
    let matchedLen = needle.length
    if (ciRegex) {
      const m = ciRegex.exec(text)
      if (!m) break
      hit = m.index
      matchedLen = m[0].length
    } else {
      hit = text.indexOf(needle, cursor)
      if (hit === -1) break
    }
    if (matchCount >= maxMatches) {
      budgetExceeded = true
      break
    }
    const prefix = text.slice(cursor, hit)
    const nextBytes = outBytes + byteLength(prefix) + byteLength(replacement)
    if (nextBytes > maxBytes) {
      budgetExceeded = true
      break
    }
    if (!parts) parts = []
    parts.push(prefix, replacement)
    outBytes = nextBytes
    matchCount += 1
    cursor = hit + matchedLen
  }

  if (!parts) {
    return { text, matchCount: 0, changed: false, budgetExceeded }
  }
  const tail = text.slice(cursor)
  if (outBytes + byteLength(tail) > maxBytes) {
    return { text, matchCount, changed: false, budgetExceeded: true }
  }
  parts.push(tail)
  const nextText = parts.join('')
  return { text: nextText, matchCount, changed: nextText !== text, budgetExceeded }
}

/**
 * Runs `regex.exec` with a hard wall-clock limit. A single synchronous exec cannot be
 * interrupted by checking the clock between matches, and the static validator cannot
 * prove every pattern linear (e.g. `[a-z]*[a-z]*[a-z]*!`), so execution happens in a
 * throwaway vm context whose timeout terminates the script.
 */
function createBoundedRegexExec(pattern, flags) {
  const sandbox = vm.createContext(Object.create(null))
  sandbox.pattern = pattern
  sandbox.flags = flags
  vm.runInContext('globalThis.re = new RegExp(pattern, flags)', sandbox)
  return (text, lastIndex, timeoutMs) => {
    sandbox.text = text
    sandbox.lastIndex = lastIndex
    const hit = vm.runInContext(
      '(function () { re.lastIndex = lastIndex; var m = re.exec(text); return m ? [m.index, m[0], re.lastIndex] : null })()',
      sandbox,
      { timeout: Math.max(1, Math.ceil(timeoutMs)) },
    )
    return hit ? { index: hit[0], matched: hit[1], lastIndex: hit[2] } : null
  }
}

function applyRegexRule(text, rule, { deadlineMs, now }) {
  const maxBytes = GEMINI_TOOL_DESCRIPTION_RULE_LIMITS.maxOutputDescriptionBytes
  const maxMatches = GEMINI_TOOL_DESCRIPTION_RULE_LIMITS.maxMatchesPerRulePerTool
  const regex = assertSafeToolDescriptionRegex(rule.pattern, normalizeFlags(rule.flags, 'regex'))
  const execBounded = createBoundedRegexExec(regex.source, regex.flags)
  let searchFrom = 0

  let cursor = 0
  let matchCount = 0
  let budgetExceeded = false
  let parts = null
  let outBytes = 0

  while (cursor <= text.length) {
    if (now() > deadlineMs) {
      budgetExceeded = true
      break
    }
    let match
    try {
      match = execBounded(text, searchFrom, deadlineMs - now())
    } catch (err) {
      if (err?.code !== 'ERR_SCRIPT_EXECUTION_TIMEOUT') throw err
      // A single exec ran past the budget: abandon this rule and leave the text as it was.
      return { text, matchCount: 0, changed: false, budgetExceeded: true }
    }
    if (!match) break
    if (matchCount >= maxMatches) {
      budgetExceeded = true
      break
    }
    const start = match.index
    const matched = match.matched
    const prefix = text.slice(cursor, start)
    const nextBytes = outBytes + byteLength(prefix) + byteLength(rule.replacement)
    if (nextBytes > maxBytes) {
      budgetExceeded = true
      break
    }
    if (!parts) parts = []
    parts.push(prefix, rule.replacement)
    outBytes = nextBytes
    matchCount += 1
    cursor = start + matched.length
    searchFrom = match.lastIndex
    if (matched.length === 0) {
      if (searchFrom >= text.length) break
      searchFrom += 1
    }
  }

  if (!parts) {
    return { text, matchCount: 0, changed: false, budgetExceeded }
  }
  const tail = text.slice(cursor)
  if (outBytes + byteLength(tail) > maxBytes) {
    return { text, matchCount, changed: false, budgetExceeded: true }
  }
  parts.push(tail)
  const nextText = parts.join('')
  return { text: nextText, matchCount, changed: nextText !== text, budgetExceeded }
}

function evaluateDescription(description, rules, { environmentId, toolName, deadlineMs, now }) {
  const before = typeof description === 'string' ? description : ''
  const bytesBefore = byteLength(before)
  if (!before || !rules.length) {
    return {
      description: before,
      matchedRuleIds: [],
      matchCount: 0,
      changed: false,
      bytesBefore,
      bytesAfter: bytesBefore,
      bytesDelta: 0,
      budgetExceeded: false,
    }
  }

  let current = before
  const matchedRuleIds = []
  let totalMatches = 0
  let budgetExceeded = false

  for (const rule of rules) {
    if (now() > deadlineMs) {
      budgetExceeded = true
      break
    }
    if (!ruleMatchesScope(rule, { environmentId, toolName })) continue
    const step =
      rule.mode === 'regex'
        ? applyRegexRule(current, rule, { deadlineMs, now })
        : applyLiteralRule(current, rule, { deadlineMs, now })
    if (step.matchCount > 0) {
      matchedRuleIds.push(rule.id)
      totalMatches += step.matchCount
      current = step.text
    }
    if (step.budgetExceeded) {
      budgetExceeded = true
      break
    }
  }

  const bytesAfter = byteLength(current)
  return {
    description: current,
    matchedRuleIds,
    matchCount: totalMatches,
    changed: current !== before,
    bytesBefore,
    bytesAfter,
    bytesDelta: bytesAfter - bytesBefore,
    budgetExceeded,
  }
}

function normalizeToolContainer(tools) {
  if (!Array.isArray(tools)) {
    throw typedError('tools 必须是数组')
  }
  const entries = []
  let totalBytes = 0
  const register = (name, description, write) => {
    if (entries.length >= GEMINI_TOOL_DESCRIPTION_RULE_LIMITS.maxPreviewTools) {
      throw typedError(`tools 数量不能超过 ${GEMINI_TOOL_DESCRIPTION_RULE_LIMITS.maxPreviewTools}`)
    }
    const desc = typeof description === 'string' ? description : ''
    const size = byteLength(desc)
    if (size > GEMINI_TOOL_DESCRIPTION_RULE_LIMITS.maxDescriptionBytes) {
      throw typedError(`单个工具描述超过 ${GEMINI_TOOL_DESCRIPTION_RULE_LIMITS.maxDescriptionBytes} 字节上限`)
    }
    totalBytes += size
    if (totalBytes > GEMINI_TOOL_DESCRIPTION_RULE_LIMITS.maxTotalInputBytes) {
      throw typedError(`工具描述总大小超过 ${GEMINI_TOOL_DESCRIPTION_RULE_LIMITS.maxTotalInputBytes} 字节上限`)
    }
    entries.push({
      index: entries.length,
      name: typeof name === 'string' ? name : '',
      description: desc,
      hasDescription: typeof description === 'string',
      write,
    })
  }

  const cloned = tools.map((tool) => {
    const obj = asObject(tool)
    if (!obj) return tool
    if (Array.isArray(obj.functionDeclarations)) {
      const nextDecls = obj.functionDeclarations.map((decl) => {
        const d = asObject(decl)
        if (!d) return decl
        const copy = { ...d }
        register(copy.name, copy.description, (nextDesc) => {
          copy.description = nextDesc
        })
        return copy
      })
      return { ...obj, functionDeclarations: nextDecls }
    }
    if (obj.type === 'function' && asObject(obj.function)) {
      const fnCopy = { ...obj.function }
      register(fnCopy.name, fnCopy.description, (nextDesc) => {
        fnCopy.description = nextDesc
      })
      return { ...obj, function: fnCopy }
    }
    const copy = { ...obj }
    register(copy.name, copy.description, (nextDesc) => {
      copy.description = nextDesc
    })
    return copy
  })

  return { cloned, entries }
}

/**
 * Pure transformation engine for Gemini tool descriptions.
 * Returns `{ tools, preview }` without mutating caller inputs.
 */
export function applyGeminiToolDescriptionRules(
  tools,
  rawConfig = DEFAULT_GEMINI_TOOL_DESCRIPTION_RULES,
  {
    platform = 'gemini',
    environmentId = null,
    budgetMs = GEMINI_TOOL_DESCRIPTION_RULE_LIMITS.defaultBudgetMs,
    now = () => performance.now(),
  } = {},
) {
  const { cloned, entries } = normalizeToolContainer(tools)
  const normalized = normalizeGeminiToolDescriptionRules(rawConfig)
  const envId = typeof environmentId === 'string' && environmentId.trim() ? environmentId.trim() : null
  const isGemini =
    String(platform || '')
      .trim()
      .toLowerCase() === 'gemini'
  const activeRules = isGemini && normalized.enabled ? normalized.rules.filter((rule) => rule.enabled) : []
  const effectiveBudgetMs =
    Number.isFinite(Number(budgetMs)) && Number(budgetMs) > 0
      ? Math.min(250, Number(budgetMs))
      : GEMINI_TOOL_DESCRIPTION_RULE_LIMITS.defaultBudgetMs
  const deadlineMs = now() + effectiveBudgetMs

  const matchedRuleSet = new Set()
  const toolReports = []
  let bytesBefore = 0
  let bytesAfter = 0
  let modifiedToolCount = 0
  let totalMatchCount = 0
  let budgetExceeded = false

  for (const entry of entries) {
    const res = evaluateDescription(entry.description, activeRules, {
      environmentId: envId,
      toolName: entry.name,
      deadlineMs,
      now,
    })
    if (entry.hasDescription && res.changed) {
      entry.write(res.description)
      modifiedToolCount += 1
    }
    for (const id of res.matchedRuleIds) matchedRuleSet.add(id)
    totalMatchCount += res.matchCount
    bytesBefore += res.bytesBefore
    bytesAfter += res.bytesAfter
    if (res.budgetExceeded) budgetExceeded = true

    toolReports.push({
      index: entry.index,
      name: entry.name,
      matched_rule_ids: res.matchedRuleIds,
      match_count: res.matchCount,
      changed: res.changed,
      bytes_before: res.bytesBefore,
      bytes_after: res.bytesAfter,
      bytes_delta: res.bytesDelta,
      schema_untouched: true,
      name_untouched: true,
    })
  }

  return {
    tools: cloned,
    preview: {
      read_only: true,
      applies_to: 'gemini_only',
      live_request_pipeline_wired: false,
      execution_order: GEMINI_TOOL_DESCRIPTION_EXECUTION_ORDER,
      enabled: isGemini && normalized.enabled,
      environment_id: envId,
      rules_evaluated: activeRules.length,
      matched_rule_ids: [...matchedRuleSet],
      summary: {
        tool_count: entries.length,
        modified_tool_count: modifiedToolCount,
        total_match_count: totalMatchCount,
        bytes_before: bytesBefore,
        bytes_after: bytesAfter,
        bytes_delta: bytesAfter - bytesBefore,
        budget_exceeded: budgetExceeded,
      },
      tools: toolReports,
    },
  }
}

/** Read-only preview helper returning only rule match IDs and byte deltas (no upstream calls, no raw prompt echo). */
export function previewGeminiToolDescriptionRules(tools, config, opts = {}) {
  return applyGeminiToolDescriptionRules(tools, config, opts).preview
}
