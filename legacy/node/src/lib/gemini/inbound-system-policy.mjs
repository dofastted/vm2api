/**
 * Pure inbound system-prompt policy engine for Google account (`target === 'antigravity'`)
 * requests.
 *
 * Scope boundary:
 * - Operates STRICTLY on the inbound system prompt text (`system`, `instructions`,
 *   leading `role: "system" | "developer"`, `systemInstruction`).
 * - NEVER mutates user, assistant, or tool messages.
 *
 * Modes (`routing.compatibility.craggemini_inbound_system_mode`):
 * - `default`: leave inbound system prompt untouched before standard normalization.
 * - `strict_pure`: directly remove/strip the inbound system prompt so Google/Antigravity
 *   runs in pure official prompt mode.
 * - `keyword_replace`: apply ordered literal/regex remove/replace rules strictly to the
 *   inbound system prompt text.
 */
import vm from 'node:vm'
import { assertSafeToolDescriptionRegex } from './tool-description-rules.mjs'

export const CRAGGEMINI_INBOUND_SYSTEM_MODES = Object.freeze(['default', 'strict_pure', 'keyword_replace'])
export const CRAGGEMINI_SYSTEM_PLACEMENTS = Object.freeze(['contents', 'system_prompt_append'])
export const CRAGGEMINI_SYSTEM_PROMPT_RULE_MATCH_TYPES = Object.freeze(['literal', 'regex'])
export const CRAGGEMINI_SYSTEM_PROMPT_RULE_ACTIONS = Object.freeze(['remove', 'replace'])

/**
 * SSOT for `routing.compatibility.craggemini_system_prompt_tag`: the XML tag name used to wrap
 * caller system directives relocated into `contents[]` (`<system_prompt>...</system_prompt>`).
 *
 * Mirrored 1:1 by Rust `gateway-sanitize::gemini_waf` (`GeminiWafConfig::system_prompt_tag`) and
 * by the panel (`web/src/features/system/google-prompt.ts`).
 */
export const CRAGGEMINI_SYSTEM_PROMPT_TAG_DEFAULT = 'system_prompt'
/** Safe XML identifier: ASCII letter first, then letters/digits/underscore/hyphen, <= 64 chars. */
export const CRAGGEMINI_SYSTEM_PROMPT_TAG_RE = /^[a-zA-Z][a-zA-Z0-9_-]{0,63}$/
/**
 * Host-reserved tags that MUST NOT be reusable as the wrapper tag (case-insensitive): reusing one
 * would let caller text masquerade as a host-owned envelope after relocation.
 */
export const CRAGGEMINI_SYSTEM_PROMPT_TAG_RESERVED = Object.freeze([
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
])

const CRAGGEMINI_SYSTEM_PROMPT_TAG_RESERVED_LOWER = new Set(
  CRAGGEMINI_SYSTEM_PROMPT_TAG_RESERVED.map((t) => t.toLowerCase()),
)

/**
 * Strip surrounding whitespace and one matched pair of angle brackets so panel users may type
 * either `system_prompt` or `<system_prompt>`. Returns the bare tag candidate (not validated).
 */
export function canonicalizeCragGeminiSystemPromptTagInput(value) {
  let raw = typeof value === 'string' ? value.trim() : ''
  if (raw.startsWith('<') && raw.endsWith('>') && raw.length >= 3) {
    raw = raw.slice(1, -1).trim()
  }
  return raw
}

/** True when `tag` is a host-reserved envelope name (case-insensitive). */
export function isReservedCragGeminiSystemPromptTag(tag) {
  return CRAGGEMINI_SYSTEM_PROMPT_TAG_RESERVED_LOWER.has(String(tag ?? '').toLowerCase())
}

/**
 * Read-path normalizer: fail-safe fallback to `system_prompt` for missing/invalid/reserved values
 * so a bad stored config can never strip the wrapper or emit a host-reserved envelope.
 */
export function normalizeCragGeminiSystemPromptTag(value) {
  const candidate = canonicalizeCragGeminiSystemPromptTagInput(value)
  if (!candidate) return CRAGGEMINI_SYSTEM_PROMPT_TAG_DEFAULT
  if (!CRAGGEMINI_SYSTEM_PROMPT_TAG_RE.test(candidate)) return CRAGGEMINI_SYSTEM_PROMPT_TAG_DEFAULT
  if (isReservedCragGeminiSystemPromptTag(candidate)) return CRAGGEMINI_SYSTEM_PROMPT_TAG_DEFAULT
  return candidate
}

/**
 * SSOT for `routing.compatibility.craggemini_custom_agent_profile`: the `agy acp --agent <name>`
 * custom agent used by zero-inject mode (`craggemini_persona_preset = zero`). Empty / invalid /
 * alias values fail safe back to `coding-agent`.
 *
 * Mirrored 1:1 by Rust `gateway-sanitize::gemini_waf::normalize_custom_agent_profile`, the panel
 * (`web/src/features/system/google-prompt.ts`), `scripts/gemini-host.py` and CRAGGemini
 * `agent_rules::resolve_custom_agent_profile`; shared vectors live in
 * `test/fixtures/gemini-custom-agent-profile-golden.json`.
 */
export const CRAGGEMINI_CUSTOM_AGENT_PROFILE_DEFAULT = 'coding-agent'
export const CRAGGEMINI_CUSTOM_AGENT_PROFILE_RE = /^[a-z0-9][a-z0-9_-]{0,63}$/
/** Names `agy` reserves plus legacy profile aliases that always mean "the default agent". */
export const CRAGGEMINI_CUSTOM_AGENT_PROFILE_RESERVED = Object.freeze([
  'all',
  'default',
  'coordinator',
  'zero',
  'general',
  'software',
  'terminal',
  'shell',
  'coding',
])
/** Third-party vendor/CLI brand tokens (and `crag`) that may not appear anywhere in the name. */
export const CRAGGEMINI_CUSTOM_AGENT_PROFILE_FORBIDDEN_TOKENS = Object.freeze([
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
])

/**
 * Returns `null` when `value` is a usable custom agent name, otherwise a short machine reason:
 * `format` | `reserved` | `brand`. Callers decide whether to reject (save path) or fall back.
 */
export function cragGeminiCustomAgentProfileProblem(value) {
  const slug = typeof value === 'string' ? value.trim() : ''
  if (!CRAGGEMINI_CUSTOM_AGENT_PROFILE_RE.test(slug)) return 'format'
  if (CRAGGEMINI_CUSTOM_AGENT_PROFILE_RESERVED.includes(slug) || slug.startsWith('coordinator-')) return 'reserved'
  if (CRAGGEMINI_CUSTOM_AGENT_PROFILE_FORBIDDEN_TOKENS.some((tok) => slug.includes(tok))) return 'brand'
  return null
}

/** Read-path normalizer: empty / invalid / reserved / brand-tainted values fall back to `coding-agent`. */
export function normalizeCragGeminiCustomAgentProfile(value) {
  if (cragGeminiCustomAgentProfileProblem(value)) return CRAGGEMINI_CUSTOM_AGENT_PROFILE_DEFAULT
  return value.trim()
}

export const TOP_LEVEL_SYSTEM_KEYS = Object.freeze([
  'system',
  'systemInstruction',
  'system_instruction',
  'instructions',
])

const PROTOCOL_OWNED_SYSTEM_KEYS = Object.freeze({
  anthropic: new Set(['system']),
  'openai-chat': new Set(),
  'openai-responses': new Set(['instructions']),
  gemini: new Set(['systemInstruction']),
})

export function stripForeignTopLevelSystemKeys(obj, protocol) {
  if (!isPlainObj(obj) || !Object.hasOwn(PROTOCOL_OWNED_SYSTEM_KEYS, protocol)) return []
  const owned = PROTOCOL_OWNED_SYSTEM_KEYS[protocol]
  const removed = []
  for (const key of TOP_LEVEL_SYSTEM_KEYS) {
    if (!owned.has(key) && Object.hasOwn(obj, key)) {
      delete obj[key]
      removed.push(key)
    }
  }
  return removed
}

export const CRAGGEMINI_SYSTEM_PROMPT_RULE_LIMITS = Object.freeze({
  maxRules: 64,
  maxIdLength: 64,
  maxPatternLength: 512,
  maxReplacementLength: 2048,
  maxMatchesPerRule: 512,
  maxOutputBytes: 512 * 1024,
  defaultBudgetMs: 50,
})

function isPlainObj(v) {
  return Boolean(v && typeof v === 'object' && !Array.isArray(v))
}

function byteLength(text) {
  return Buffer.byteLength(String(text ?? ''), 'utf8')
}

function escapeLiteralRegex(needle) {
  return String(needle).replace(/[.*+?^${}()|[\]\\]/g, '\\$&')
}

function headerValue(headers, key) {
  if (!headers || typeof headers !== 'object') return ''
  const target = key.toLowerCase()
  for (const [k, v] of Object.entries(headers)) {
    if (k.toLowerCase() === target) {
      return Array.isArray(v) ? v.join(' ') : String(v ?? '')
    }
  }
  return ''
}

const AGY_CLI_HEADER_RE = /(?:^|[\s(])(?:antigravity(?:[-_]?cli)?|agy(?:[-_]?cli)?)(?:\/[\d.]|\b)/i
const AGY_CLI_SYSTEM_SIGNATURES = [
  /<identity>\s*You\s+are\s+Antigravity\b/i,
  /\bYou\s+are\s+Antigravity\b[^.\n]{0,160}\b(?:Google\s+Deep[Mm]ind|agentic\s+AI)\b/i,
  /\bYou\s+are\s+Antigravity\b[\s\S]{0,4000}<\/identity>/i,
  /<user_information>[\s\S]{0,2000}\.gemini\/antigravity-cli\b/i,
  /\bantigravity-cli\/builtin\/skills\b/i,
]

/**
 * Detect whether an inbound request originates from `agy` CLI (Antigravity CLI)
 * using request headers (`User-Agent` / `X-Client-Name`) or distinctive `agy` CLI
 * inbound system prompt signatures.
 *
 * Intentionally strict so non-`agy` CLIs (Claude Code, Codex, omp/pi, DeepSeek,
 * hermes, openclaw, Gemini CLI) and ordinary prompts mentioning "antigravity"
 * never false-positive.
 */
export function isAgyCliRequest({ headers = {}, systemText = '' } = {}) {
  const ua = `${headerValue(headers, 'user-agent')} ${headerValue(headers, 'x-client-name')}`.trim()
  if (ua && AGY_CLI_HEADER_RE.test(ua)) return true
  if (typeof systemText === 'string' && systemText) {
    const sample = systemText.slice(0, 16_384)
    for (const re of AGY_CLI_SYSTEM_SIGNATURES) {
      if (re.test(sample)) return true
    }
  }
  return false
}

export function normalizeCragGeminiInboundSystemMode(value) {
  const raw = typeof value === 'string' ? value.trim().toLowerCase() : ''
  if (raw === 'strict_pure' || raw === 'keyword_replace') return raw
  return 'default'
}

export function normalizeCragGeminiSystemPlacement(value) {
  const raw = typeof value === 'string' ? value.trim().toLowerCase() : ''
  if (raw === 'system_prompt_append' || raw === 'system' || raw === 'append' || raw === 'system_instruction') {
    return 'system_prompt_append'
  }
  if (
    raw === 'contents' ||
    raw === 'user_attachment' ||
    raw === 'userattachment' ||
    raw === 'attach' ||
    raw === 'user_contents'
  ) {
    return 'contents'
  }
  return 'contents'
}

export function normalizeCragGeminiSystemPromptRules(raw) {
  if (!Array.isArray(raw)) return []
  const out = []
  for (let i = 0; i < raw.length && out.length < CRAGGEMINI_SYSTEM_PROMPT_RULE_LIMITS.maxRules; i += 1) {
    const item = raw[i]
    if (!isPlainObj(item)) continue
    const id =
      typeof item.id === 'string' ? item.id.trim().slice(0, CRAGGEMINI_SYSTEM_PROMPT_RULE_LIMITS.maxIdLength) : ''
    if (!id) continue
    const pattern = typeof item.pattern === 'string' ? item.pattern : ''
    if (!pattern || pattern.length > CRAGGEMINI_SYSTEM_PROMPT_RULE_LIMITS.maxPatternLength) continue
    const matchType = item.match_type === 'regex' || item.match_type === 'literal' ? item.match_type : 'literal'
    const action = item.action === 'replace' || item.action === 'remove' ? item.action : 'remove'
    const caseSensitive = item.case_sensitive === true
    const enabled = item.enabled !== false
    const rawReplacement = typeof item.replacement === 'string' ? item.replacement : ''
    const replacement =
      action === 'remove' ? '' : rawReplacement.slice(0, CRAGGEMINI_SYSTEM_PROMPT_RULE_LIMITS.maxReplacementLength)
    out.push({
      id,
      enabled,
      match_type: matchType,
      pattern,
      action,
      replacement,
      case_sensitive: caseSensitive,
    })
  }
  return out
}

/**
 * Validate `craggemini_inbound_system_mode` and `craggemini_system_prompt_rules`
 * inside `routing.compatibility` for PUT /api/panel/routing.
 * Returns a list of human-readable problems; empty means valid.
 */
export function validateCragGeminiInboundSystemConfig(compat = {}) {
  if (!isPlainObj(compat)) return []
  const problems = []
  if (
    Object.hasOwn(compat, 'craggemini_preserve_thought_signatures') &&
    typeof compat.craggemini_preserve_thought_signatures !== 'boolean'
  ) {
    problems.push('craggemini_preserve_thought_signatures 必须是布尔值')
  }
  if (compat.craggemini_inbound_system_mode != null && String(compat.craggemini_inbound_system_mode).trim() !== '') {
    const raw = String(compat.craggemini_inbound_system_mode).trim()
    if (!CRAGGEMINI_INBOUND_SYSTEM_MODES.includes(raw)) {
      problems.push(`craggemini_inbound_system_mode 必须是 ${CRAGGEMINI_INBOUND_SYSTEM_MODES.join(' / ')}，收到 ${raw}`)
    }
  }
  if (compat.craggemini_system_placement != null) {
    if (typeof compat.craggemini_system_placement !== 'string') {
      problems.push(
        `craggemini_system_placement 必须是 ${CRAGGEMINI_SYSTEM_PLACEMENTS.join(' / ')}，收到 ${String(compat.craggemini_system_placement)}`,
      )
    } else if (compat.craggemini_system_placement.trim() !== '') {
      const rawPlacement = compat.craggemini_system_placement.trim()
      if (!CRAGGEMINI_SYSTEM_PLACEMENTS.includes(rawPlacement)) {
        problems.push(
          `craggemini_system_placement 必须是 ${CRAGGEMINI_SYSTEM_PLACEMENTS.join(' / ')}，收到 ${rawPlacement}`,
        )
      }
    }
  }
  if (compat.craggemini_system_prompt_tag != null) {
    if (typeof compat.craggemini_system_prompt_tag !== 'string') {
      problems.push(`craggemini_system_prompt_tag 必须是字符串，收到 ${String(compat.craggemini_system_prompt_tag)}`)
    } else if (compat.craggemini_system_prompt_tag.trim() !== '') {
      const rawTag = canonicalizeCragGeminiSystemPromptTagInput(compat.craggemini_system_prompt_tag)
      if (!CRAGGEMINI_SYSTEM_PROMPT_TAG_RE.test(rawTag)) {
        problems.push(
          `craggemini_system_prompt_tag 必须匹配 ${CRAGGEMINI_SYSTEM_PROMPT_TAG_RE.source}（字母开头，仅含字母/数字/下划线/连字符，最长 64 字符），收到 ${compat.craggemini_system_prompt_tag}`,
        )
      } else if (isReservedCragGeminiSystemPromptTag(rawTag)) {
        problems.push(`craggemini_system_prompt_tag 不能使用宿主保留标签，收到 ${rawTag}`)
      }
    }
  }
  if (compat.craggemini_custom_agent_profile != null) {
    if (typeof compat.craggemini_custom_agent_profile !== 'string') {
      problems.push(
        `craggemini_custom_agent_profile 必须是字符串，收到 ${String(compat.craggemini_custom_agent_profile)}`,
      )
    } else if (compat.craggemini_custom_agent_profile.trim() !== '') {
      const raw = compat.craggemini_custom_agent_profile.trim()
      const reason = cragGeminiCustomAgentProfileProblem(raw)
      if (reason === 'format') {
        problems.push(
          `craggemini_custom_agent_profile 必须匹配 ${CRAGGEMINI_CUSTOM_AGENT_PROFILE_RE.source}（小写字母或数字开头，仅含小写字母/数字/下划线/连字符，最长 64 字符），收到 ${raw}`,
        )
      } else if (reason === 'reserved') {
        problems.push(`craggemini_custom_agent_profile 不能使用保留名称，收到 ${raw}`)
      } else if (reason === 'brand') {
        problems.push(`craggemini_custom_agent_profile 不能包含第三方品牌名，收到 ${raw}`)
      }
    }
  }
  if (compat.craggemini_system_prompt_rules != null) {
    const rules = compat.craggemini_system_prompt_rules
    if (!Array.isArray(rules)) {
      problems.push('craggemini_system_prompt_rules 必须是数组')
    } else if (rules.length > CRAGGEMINI_SYSTEM_PROMPT_RULE_LIMITS.maxRules) {
      problems.push(`craggemini_system_prompt_rules 最多允许 ${CRAGGEMINI_SYSTEM_PROMPT_RULE_LIMITS.maxRules} 条规则`)
    } else {
      for (let i = 0; i < rules.length; i += 1) {
        const prefix = `craggemini_system_prompt_rules[${i}]`
        const rule = rules[i]
        if (!isPlainObj(rule)) {
          problems.push(`${prefix} 必须是对象`)
          continue
        }
        if (typeof rule.id !== 'string' || !rule.id.trim()) {
          problems.push(`${prefix}.id 必须是非空字符串`)
        } else if (rule.id.trim().length > CRAGGEMINI_SYSTEM_PROMPT_RULE_LIMITS.maxIdLength) {
          problems.push(`${prefix}.id 长度不能超过 ${CRAGGEMINI_SYSTEM_PROMPT_RULE_LIMITS.maxIdLength} 字符`)
        }
        if (rule.enabled !== undefined && typeof rule.enabled !== 'boolean') {
          problems.push(`${prefix}.enabled 必须是布尔值`)
        }
        const matchType = rule.match_type === undefined ? 'literal' : rule.match_type
        if (!CRAGGEMINI_SYSTEM_PROMPT_RULE_MATCH_TYPES.includes(matchType)) {
          problems.push(
            `${prefix}.match_type 必须是 ${CRAGGEMINI_SYSTEM_PROMPT_RULE_MATCH_TYPES.join(' / ')}，收到 ${String(matchType)}`,
          )
        }
        const action = rule.action === undefined ? 'remove' : rule.action
        if (!CRAGGEMINI_SYSTEM_PROMPT_RULE_ACTIONS.includes(action)) {
          problems.push(
            `${prefix}.action 必须是 ${CRAGGEMINI_SYSTEM_PROMPT_RULE_ACTIONS.join(' / ')}，收到 ${String(action)}`,
          )
        }
        if (rule.case_sensitive !== undefined && typeof rule.case_sensitive !== 'boolean') {
          problems.push(`${prefix}.case_sensitive 必须是布尔值`)
        }
        if (rule.replacement !== undefined) {
          if (typeof rule.replacement !== 'string') {
            problems.push(`${prefix}.replacement 必须是字符串`)
          } else if (rule.replacement.length > CRAGGEMINI_SYSTEM_PROMPT_RULE_LIMITS.maxReplacementLength) {
            problems.push(
              `${prefix}.replacement 长度不能超过 ${CRAGGEMINI_SYSTEM_PROMPT_RULE_LIMITS.maxReplacementLength} 字符`,
            )
          }
        }
        if (typeof rule.pattern !== 'string' || !rule.pattern) {
          problems.push(`${prefix}.pattern 必须是非空字符串`)
        } else if (rule.pattern.length > CRAGGEMINI_SYSTEM_PROMPT_RULE_LIMITS.maxPatternLength) {
          problems.push(`${prefix}.pattern 长度不能超过 ${CRAGGEMINI_SYSTEM_PROMPT_RULE_LIMITS.maxPatternLength} 字符`)
        } else if (matchType === 'regex') {
          const flags = rule.case_sensitive === true ? 'g' : 'gi'
          try {
            assertSafeToolDescriptionRegex(rule.pattern, flags, `${prefix}.pattern`, {
              maxPatternLength: CRAGGEMINI_SYSTEM_PROMPT_RULE_LIMITS.maxPatternLength,
            })
          } catch (err) {
            problems.push(err?.message || `${prefix}.pattern 正则无效或不安全`)
          }
        }
      }
    }
  }
  return problems
}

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

function applyLiteralRule(text, rule, { deadlineMs, now }) {
  const maxBytes = CRAGGEMINI_SYSTEM_PROMPT_RULE_LIMITS.maxOutputBytes
  const maxMatches = CRAGGEMINI_SYSTEM_PROMPT_RULE_LIMITS.maxMatchesPerRule
  const replacement = rule.action === 'remove' ? '' : rule.replacement
  const flags = rule.case_sensitive ? 'g' : 'gi'
  const re = new RegExp(escapeLiteralRegex(rule.pattern), flags)

  let cursor = 0
  let matchCount = 0
  let parts = null
  let outBytes = 0

  while (cursor <= text.length) {
    if (now() > deadlineMs) {
      return { text, changed: false, budgetExceeded: true }
    }
    const match = re.exec(text)
    if (!match) break
    if (matchCount >= maxMatches) {
      return { text, changed: false, budgetExceeded: true }
    }
    const start = match.index
    const matched = match[0]
    const prefix = text.slice(cursor, start)
    const nextBytes = outBytes + byteLength(prefix) + byteLength(replacement)
    if (nextBytes > maxBytes) {
      return { text, changed: false, budgetExceeded: true }
    }
    if (!parts) parts = []
    parts.push(prefix, replacement)
    outBytes = nextBytes
    matchCount += 1
    cursor = start + matched.length
    if (matched.length === 0) {
      if (re.lastIndex >= text.length) break
      re.lastIndex += 1
    }
  }
  if (!parts) return { text, changed: false, budgetExceeded: false }
  const tail = text.slice(cursor)
  if (outBytes + byteLength(tail) > maxBytes) {
    return { text, changed: false, budgetExceeded: true }
  }
  parts.push(tail)
  const nextText = parts.join('')
  return { text: nextText, changed: nextText !== text, budgetExceeded: false }
}

function applyRegexRule(text, rule, { deadlineMs, now }) {
  const maxBytes = CRAGGEMINI_SYSTEM_PROMPT_RULE_LIMITS.maxOutputBytes
  const maxMatches = CRAGGEMINI_SYSTEM_PROMPT_RULE_LIMITS.maxMatchesPerRule
  const replacement = rule.action === 'remove' ? '' : rule.replacement
  const flags = rule.case_sensitive ? 'g' : 'gi'
  let regex
  try {
    regex = assertSafeToolDescriptionRegex(rule.pattern, flags, 'pattern', {
      maxPatternLength: CRAGGEMINI_SYSTEM_PROMPT_RULE_LIMITS.maxPatternLength,
    })
  } catch {
    return { text, changed: false, budgetExceeded: false }
  }
  const execBounded = createBoundedRegexExec(regex.source, regex.flags)

  let searchFrom = 0
  let cursor = 0
  let matchCount = 0
  let parts = null
  let outBytes = 0

  while (cursor <= text.length) {
    if (now() > deadlineMs) {
      return { text, changed: false, budgetExceeded: true }
    }
    let match
    try {
      match = execBounded(text, searchFrom, deadlineMs - now())
    } catch (err) {
      if (err?.code !== 'ERR_SCRIPT_EXECUTION_TIMEOUT') return { text, changed: false, budgetExceeded: false }
      return { text, changed: false, budgetExceeded: true }
    }
    if (!match) break
    if (matchCount >= maxMatches) {
      return { text, changed: false, budgetExceeded: true }
    }
    const start = match.index
    const matched = match.matched
    const prefix = text.slice(cursor, start)
    const nextBytes = outBytes + byteLength(prefix) + byteLength(replacement)
    if (nextBytes > maxBytes) {
      return { text, changed: false, budgetExceeded: true }
    }
    if (!parts) parts = []
    parts.push(prefix, replacement)
    outBytes = nextBytes
    matchCount += 1
    cursor = start + matched.length
    searchFrom = match.lastIndex
    if (matched.length === 0) {
      if (searchFrom >= text.length) break
      searchFrom += 1
    }
  }
  if (!parts) return { text, changed: false, budgetExceeded: false }
  const tail = text.slice(cursor)
  if (outBytes + byteLength(tail) > maxBytes) {
    return { text, changed: false, budgetExceeded: true }
  }
  parts.push(tail)
  const nextText = parts.join('')
  return { text: nextText, changed: nextText !== text, budgetExceeded: false }
}

/**
 * Apply the configured Google-account inbound system-prompt policy strictly to
 * the inbound system prompt text.
 *
 * When the inbound request originates from `agy` CLI (detected via headers or
 * distinctive `agy` CLI system prompt signatures), its inbound system prompt is
 * always stripped automatically to prevent double system prompts.
 */
export function applyCragGeminiInboundSystemPolicy(inboundSystemText, policy = {}, opts = {}) {
  const text = typeof inboundSystemText === 'string' ? inboundSystemText : ''
  if (opts?.stripAgyCli !== false && isAgyCliRequest({ headers: opts?.headers, systemText: text })) {
    return {
      text: '',
      changed: text.length > 0,
      mode: 'agy_cli_strip',
      appliedRuleIds: ['inbound_system_agy_cli_strip'],
      stripped: true,
      agyCliDetected: true,
    }
  }

  const mode = normalizeCragGeminiInboundSystemMode(policy?.inboundSystemMode ?? policy?.craggemini_inbound_system_mode)

  if (mode === 'default') {
    return { text, changed: false, mode, appliedRuleIds: [], stripped: false, agyCliDetected: false }
  }

  if (mode === 'strict_pure') {
    return {
      text: '',
      changed: text.length > 0,
      mode,
      appliedRuleIds: ['inbound_system_strict_pure'],
      stripped: true,
      agyCliDetected: false,
    }
  }

  // mode === 'keyword_replace'
  if (!text) {
    return { text: '', changed: false, mode, appliedRuleIds: [], stripped: false, agyCliDetected: false }
  }

  const rawRules = policy?.systemPromptRules ?? policy?.craggemini_system_prompt_rules
  const rules = normalizeCragGeminiSystemPromptRules(rawRules)
  if (!rules.length) {
    return { text, changed: false, mode, appliedRuleIds: [], stripped: false, agyCliDetected: false }
  }

  const now = typeof opts.now === 'function' ? opts.now : () => performance.now()
  const budgetMs =
    Number.isFinite(opts.budgetMs) && opts.budgetMs > 0
      ? opts.budgetMs
      : CRAGGEMINI_SYSTEM_PROMPT_RULE_LIMITS.defaultBudgetMs
  const deadlineMs = now() + budgetMs

  let current = text
  const appliedRuleIds = []
  for (const rule of rules) {
    if (!rule.enabled) continue
    if (!current) break
    if (now() > deadlineMs) break
    const res =
      rule.match_type === 'regex'
        ? applyRegexRule(current, rule, { deadlineMs, now })
        : applyLiteralRule(current, rule, { deadlineMs, now })
    if (res.changed) {
      current = res.text
      appliedRuleIds.push(rule.id)
    }
    if (res.budgetExceeded) break
  }

  return {
    text: current,
    changed: current !== text,
    mode,
    appliedRuleIds,
    stripped: Boolean(text.trim() && !current.trim()),
  }
}
