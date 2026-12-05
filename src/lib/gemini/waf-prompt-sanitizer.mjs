/**
 * Standalone, decoupled Gemini front-end WAF 429 prompt sanitizer (SSOT).
 *
 * Ported from Antigravity-Manager's `WAF429_prompt_sanitizer_core.rs` / `prompt_sanitizer.rs`
 * with pluggable callback injection so identity/persona/brand handling is strictly caller-owned
 * and NEVER leaks Antigravity official identity copy into the Google API Key direct channel.
 *
 * Core invariants:
 * - Pure, deterministic, strictly idempotent (`sanitize(sanitize(x)) === sanitize(x)`).
 * - Copy-on-write: never mutates caller objects or arrays; returns original references on no-op.
 * - Three-track scoping (`system` / `anchored` / `content`) with KV-cache prefix stability:
 *   `leadingInjectionBoundary` scans strictly within `contents.slice(0, firstModelTurn(contents))`
 *   so turn 2+ never retroactively reclassifies turn 1.
 * - Thought / signed part immutability: parts with `thought === true`, `thoughtSignature`, or
 *   `thought_signature` are byte-immutable and never pruned; `ensureThoughtBlockFirst` moves only
 *   explicit `thought === true` blocks to index 0 (never signed non-thought parts).
 * - Code-block protection: fenced (` ``` ` / ` ~~~ `) blocks protected in Header track; fenced +
 *   inline (`` `...` ``) blocks protected in System/Anchored identity, marker, and dedupe passes.
 * - Zero Session Touch & Zero Delimiter Touch (`<environment*>` is explicitly NOT an anchor tag).
 * - ReDoS-safe linear-time regexes and fast-path substring short-circuiting.
 */

export const PI_CODEMODE_SCAN_MAX_CHARS = 20_000
export const DEFAULT_TEXT_DATA_URL_MIN_CHARS = 8192
export const MAX_TEXT_DATA_URL_ATTACHMENTS = 16
export const MAX_TEXT_DATA_URL_ATTACHED_CHARS = 15 * 1024 * 1024

export const PART_SCOPE = Object.freeze({
  SYSTEM: 'system',
  CONTENT: 'content',
  ANCHORED: 'anchored',
})

export const SYSTEM_PROMPT_END_MARKERS = Object.freeze(['--- [SYSTEM_PROMPT_END] ---', '[SYSTEM_PROMPT_END]'])

const PLACEHOLDER_PREFIX = '__PROMPT_SANITIZER_CODE_BLOCK_'
const CODE_BLOCK_PLACEHOLDER_RE = /__PROMPT_SANITIZER_CODE_BLOCK_(\d+)__/g
const FENCED_CODE_BLOCK_RE = /(?:```[\s\S]*?```|~~~[\s\S]*?~~~)/g
const FULL_CODE_BLOCK_RE = /(?:```[\s\S]*?```|~~~[\s\S]*?~~~|`[^`\r\n]+`)/g

// Header-track WAF stripping patterns (horizontal whitespace only so blank lines are preserved)
const RE_BILLING_HEADER_LINE =
  /^[ \t]*(?:x-[a-z0-9_-]*billing[a-z0-9_-]*|[a-z0-9_-]+-billing-(?:header|metadata|token|info)):[^\r\n]*(?:\r?\n)?/gim
const RE_CC_TELEMETRY_HEADER_LINE =
  /^[ \t]*x-[a-z0-9_-]+:[^\r\n]*(?:cc_version|cc_entrypoint|cc_workload|cc_is_subagent|cc_prev_req|cc_prompt_id|cc_turn_origin|cch=)[^\r\n]*(?:\r?\n)?/gim
const RE_VENDOR_META_HEADER_LINE =
  /^[ \t]*x-(?:claude-code|codex|opencode|cursor|cline|aider)-(?:billing|telemetry|attribution|session-meta)[a-z0-9_-]*:[^\r\n]*(?:\r?\n)?/gim
const RE_MID_ANTHROPIC_BILLING_HEADER = /x-anthropic-billing-header:[^\r\n]*/gi
const RE_ANTHROPIC_BILLING_LINE = /^[ \t]*x-anthropic-billing-header:[^\r\n]*(?:\r?\n)?/gim
const RE_SDK_INTRO_LINES =
  /(?:You are a Claude agent, built on Anthropic(?:'s|’s) Claude Agent SDK\.|You are Claude Code, Anthropic(?:'s|’s) official CLI for Claude, running within the Claude Agent SDK\.|You are an interactive agent that helps users with software engineering tasks\.[^\r\n]*)(?:\r?\n)?/gi

// Issue #3781 CTF & security policy block
const RE_SECURITY_CTF_POLICY =
  /(?:^|\r?\n)[ \t]*IMPORTANT:\s*Assist with (?:authorized\s+)?security testing[\s\S]*?(?:defensive use cases[ \t]*\.?|(?:\r?\n)+[ \t]*#\s*Harness\b)/gi
const RE_HARNESS_LINE_TERMINATOR = /(?:\r?\n)+[ \t]*#\s*harness\b/gi
const RE_ENDS_WITH_HARNESS = /(?:\r?\n)+[ \t]*#\s*harness\b$/i
const RE_FOLLOWED_BY_HARNESS = /^(?:[ \t]*\r?\n)+[ \t]*#\s*harness\b/i
const RE_DEFENSIVE_USE_CASES = /defensive use cases/gi

// Semantic equivalent rewrites (#3965, #3969, #3975, #3982, #3983, Pi codemode)
const RE_AGENT_TOOL_GUIDELINES =
  /\bprefer\s+(?:the\s+)?read_file,\s*edit_file,?\s+and\s+write_file\s+over\s+cat\/sed\b|\balways\s+read_file\s+before\s+edit_file\b|\bcall\s+read_file\s+on\s+(?:its\s+)?SKILL\.md\b|\bGoogle\s+model\s+operational\s+(?:directives|guidelines)\b|\btools\.opencode\.session[-_]move\b/gi
const RE_WORKBUDDY_POWERED_BY = /^[ \t]*this\s+conversation\s+is\s+powered\s+by\s+([A-Za-z0-9_.:/-]+)[ \t]*(\r?)$/gim
const RE_CODEX_DESKTOP_CONTEXT = /^[ \t]*#[ \t]*codex\s+desktop\s+context[ \t]*(\r?)$/gim
const RE_CODEX_ROLE_PREFIX = /\bas\s+codex:/gi
const RE_DSH_BROWSER_CONTEXT =
  /\bthe\s+browser\s+provides\s+no\s+implicit\s+dom,\s*route,?\s+or\s+screenshot\s+context\b/gi
const RE_PI_CODEMODE = /\b(codem)o(de)\b/gi

// Anchored tag matcher (`<system*>` / `<identity*>` ONLY; explicitly excludes `<environment*>`)
const RE_ANCHOR_TAG = /<(\/?)((?:system|identity)(?:[-_.][a-z0-9_.-]*|[0-9]+)?)(?:\s[^<>]*)?>/gi

// Linear single-pass XML tag scanner for System-track inner normalization (non-overlapping `\s[^<>]*`)
const RE_XML_TAG_SCANNER = /<(\/?)([a-zA-Z0-9_-]+)(?:\s[^<>]*)?>/g

// Identity & competitor-brand patterns (pluggable via `normalizeTextIdentityWith` / `replaceBrandsInIdentitySentences`)
const RE_STRUCTURED_IDENTITY_LINE =
  /^([ \t]*[-*•]?[ \t]*(?:identity|role|name|agent|身份|角色|名称)[ \t]*[:：][ \t]*)([^\r\n]+)/gim
const RE_STRUCTURED_IDENTITY_BODY =
  /\b(?:created|built|made|developed|designed|trained|powered|maintained|published|released|provided|authored|written)[ \t]+(?:by|on|upon|at|for)\b|\bby[ \t]+[a-z0-9_-]+|\bbased[ \t]+on\b|\brunning[ \t]+(?:inside|in|within|on)\b|\bintegrated[ \t]+(?:into|in)\b|(?:由|开发|制作|构建|训练|推出|基于|运行[在于])|\b(?:jeikcode|opencode|openclaw|claude(?:[ \t]+code|[ \t]+agent)?|cursor|cascade|codeium|cline|roo[ \t]+code|aider|kilocode|hermes|codex|devin|dsh)\b|\b[\w'-]+(?:code|studio|claw)\b/i
const RE_STRUCTURED_IDENTITY_PREFIX_ONLY = /^[-*•]?[ \t]*(?:identity|role|name|agent|身份|角色|名称)[ \t]*[:：][ \t]*$/i

// Broad identity declaration: disjoint single-char classes (ReDoS-proof in V8; preserves decimal versions like `3.8`)
const RE_IDENTITY_DECLARATION = new RegExp(
  '(?:' +
    "\\b(?:you[ \\t]+are|you're|i[ \\t]+am|i'm|act[ \\t]+as)\\b[ \\t,，:：]*" +
    "(?:(?:an?[ \\t]+)?(?:[\\w'-]+[ \\t,，]+){0,8}(?:ai[ \\t,，]+)?(?:agent|assistant|ai|tool|cli|programmer|companion|engineer|bot)\\b)?" +
    '((?:[^\\s.,，!?。！？;；\\r\\n<>]|[ \\t]|(?<=\\d)\\.(?=\\d)){0,15}?[ \\t,，]{0,16}(?:(?:which|that|who)[ \\t]+(?:is|was)[ \\t]+)?)' +
    '(?:\\b(?:created|built|made|developed|designed|trained|powered|maintained|published|released|provided|authored|written)[ \\t]+(?:by|on|upon|at|for)[ \\t]+|\\bby[ \\t]+|based[ \\t]+on[ \\t]+|running[ \\t]+(?:inside|in|within|on)[ \\t]+|integrated[ \\t]+(?:into|in)[ \\t]+)' +
    '(?:[^\\s.,，。!?！？;；\\r\\n<>]|[ \\t]|(?<=\\d)\\.(?=\\d))+' +
    '|' +
    '(?:你是|我是)[ \\t,，:：]*[^.!?。！？\\r\\n<>]{0,50}?(?:由|开发|制作|构建|训练|推出|基于|运行[在于])[^.!?。！？\\r\\n<>]{1,60}' +
    ')([.,，。!?！？;；]?)',
  'gi',
)

const RE_KNOWN_CLIENT_DECLARATION =
  /\b(?:you[ \t]+are|you're)[ \t]+(?:claude[ \t]+code[ \t,，]+(?:anthropic(?:'s|’s)[ \t]+)?official[ \t]+cli[ \t]+for[ \t]+claude(?:[ \t,，]+running[ \t]+within[ \t]+(?:the[ \t]+)?claude[ \t]+agent[ \t]+sdk)?|(?:an?[ \t]+)?interactive[ \t]+(?:agent|cli[ \t]+tool)(?:[ \t]+that[ \t]+helps[ \t]+users[ \t]+with[ \t]+software[ \t]+engineering[ \t]+tasks)?|opencode(?:[ \t]*,[ \t]*an?[ \t]+interactive[ \t]+cli[ \t]+tool(?:[ \t]+that[ \t]+helps[ \t]+users[ \t]+with[ \t]+software[ \t]+engineering[ \t]+tasks)?)?|(?:an?[ \t]+)?personal[ \t]+assistant[ \t]+running[ \t]+(?:inside|in|within)[ \t]+openclaw|openclaw|cursor(?:[ \t]+ai)?(?:[ \t]*,[ \t]*an?[ \t]+intelligent[ \t]+programming[ \t]+assistant(?:[ \t]+integrated[ \t]+into[ \t]+cursor(?:[ \t]+editor)?)?)?|cascade(?:[ \t]*,[ \t]*an?[ \t]+ai[ \t]+pair[ \t]+programmer(?:[ \t]+by[ \t]+codeium)?)?|cline(?:[ \t]*,[ \t]*an?[ \t]+(?:highly[ \t]+skilled[ \t]+)?software[ \t]+engineer(?:[ \t]+with[ \t]+extensive[ \t]+knowledge[ \t]+in[ \t]+many[ \t]+programming[ \t]+languages)?)?|roo[ \t]+code|aider(?:[ \t]*,[ \t]*an?[ \t]+expert[ \t]+software[ \t]+engineer)?|kilocode(?:[ \t]*,[ \t]*an?[ \t]+ai[ \t]+coding[ \t]+assistant)?|dsh(?:[ \t]*,[ \t]*an?[ \t]+automated[ \t]+software[ \t]+development[ \t]+harness)?|devin(?:[ \t]*,[ \t]*an?[ \t]+autonomous[ \t]+software[ \t]+engineer)?|codex(?:[ \t]*,[ \t]*(?:an?[ \t]+)?(?:ai[ \t]+)?(?:coding[ \t]+)?(?:assistant|agent))?|(?:[\w'-]+(?:code|studio|claw)|[\w'-]+[ \t]+(?:code|studio|claw)|pi)(?:[ \t]+(?:ai[ \t]+)?(?:coding[ \t]+)?(?:agent|assistant))?)\b([.,，。!?！？;；]?)/gi

// Longer CJK tokens precede shorter prefixes (`通义千问|通义灵码` before `通义`)
const RE_COMPETITOR_BRANDS =
  /\b(?:openai|anthropic|qwen|bytedance|tencent|xiaomi|huawei|deepseek|baidu|mistral|cohere)\b|(?:字节跳动|腾讯|小米|华为|通义千问|通义灵码|通义|百度|文心一言|文心快码|深度求索|豆包|混元)/gi
const RE_COMPETITOR_BRANDS_TEST =
  /\b(?:openai|anthropic|qwen|bytedance|tencent|xiaomi|huawei|deepseek|baidu|mistral|cohere)\b|(?:字节跳动|腾讯|小米|华为|通义千问|通义灵码|通义|百度|文心一言|文心快码|深度求索|豆包|混元)/i

const RE_STANDALONE_PROVENANCE_DECLARATION =
  /^[ \t]*[-*•]?[ \t]*(?:(?:(?:powered|created|built|made|developed|designed|trained|maintained|published|released|provided|authored|written)[ \t]+(?:by|on|upon|at|for)|based[ \t]+on|running[ \t]+(?:inside|in|within|on)|integrated[ \t]+(?:into|in)|architecture[ \t]+(?:by|under)|model[ \t]+(?:by|from|under))\b|(?:(?:本?模型|本?助手|本?ai|系统)?(?:由|基于|采用)[^.!?。！？\r\n]{0,25}?(?:开发|制作|构建|训练|推出|提供|打造|架构|模型)))/i

const RE_MALFORMED_PUNCTUATION = /([.。])[ \t]*([,，])[ \t]*/g
const RE_MULTI_NEWLINE = /\n{3,}/g

// Inline base64 data URL header (supports JSON-escaped `\/` slashes)
const RE_TEXT_DATA_URL_HEADER = /data:([a-z]+\\{0,3}\/[a-z0-9.+-]+)(?:;[a-z0-9.+_-]+(?:=[a-z0-9.+_-]+)?)*;base64,/gi
const RE_BASE64_MARKER = /base64,/i
const RE_STD_BASE64 = /^[A-Za-z0-9+/]+={0,2}$/
const RE_URL_BASE64 = /^[A-Za-z0-9_-]+={0,2}$/
const PNG_IEND = Buffer.from('IEND', 'ascii')
const JPEG_EOI = Buffer.from([0xff, 0xd9])

const CROSS_CLAUSE_MARKERS = Object.freeze([
  ' and ',
  ' or ',
  ' but ',
  ' so ',
  ' while ',
  ' if ',
  ' when ',
  ' it ',
  ' they ',
])

const SAFE_APPOSITIVE_CONTINUATIONS = new Set([
  'and',
  'but',
  'or',
  'so',
  'then',
  'however',
  'also',
  'yet',
  'while',
  'whereas',
])

const IDENTITY_FAST_MARKERS = Object.freeze([
  // Attribution & relation verbs
  'created by',
  'built by',
  'built on',
  'built for',
  'made by',
  'developed by',
  'designed by',
  'designed for',
  'trained by',
  'powered by',
  'maintained by',
  'published by',
  'released by',
  'provided by',
  'authored by',
  'written by',
  'based on',
  'running inside',
  'running within',
  'running in',
  'running on',
  'integrated into',
  'integrated in',
  'architecture by',
  'architecture under',
  'model by',
  'model from',
  'model under',
  // Identity + attribution short phrases
  'agent by',
  'assistant by',
  'ai by',
  'cli by',
  'bot by',
  'programmer by',
  'engineer by',
  // Known third-party CLI / platform fingerprints
  'claude code',
  'claude agent',
  'interactive agent',
  'interactive cli',
  'software engineering',
  'opencode',
  'openclaw',
  'cursor',
  'cascade',
  'codeium',
  'aider',
  'cline',
  'roo code',
  'kilocode',
  'hermes',
  'codex',
  'anthropic',
  'dsh',
  'devin',
  'inflection',
  'grok',
  'xai',
  'code',
  'studio',
  'claw',
  'pi',
  'jeikcode',
  'atomcode',
  // Competitor brands
  'openai',
  'qwen',
  'bytedance',
  'tencent',
  'xiaomi',
  'huawei',
  'deepseek',
  'baidu',
  'mistral',
  'cohere',
  '字节跳动',
  '腾讯',
  '小米',
  '华为',
  '通义',
  '百度',
  '文心',
  '深度求索',
  '豆包',
  '混元',
  // Structured key-value markers
  'identity:',
  'identity：',
  '- identity',
  'role:',
  'role：',
  '- role',
  'name:',
  'name：',
  'agent:',
  'agent：',
  '身份:',
  '身份：',
  '角色:',
  '角色：',
  '名称:',
  '名称：',
  // CJK identity & provenance markers
  '由',
  '基于',
  '采用',
  '开发',
  '制作',
  '构建',
  '训练',
  '推出',
  '助手',
  '助理',
  '运行在',
  '运行于',
])

const BILLING_FAST_MARKERS = Object.freeze([
  'billing',
  'cc_version',
  'cc_entrypoint',
  'cc_workload',
  'cc_is_subagent',
  'cc_prev_req',
  'cc_prompt_id',
  'cc_turn_origin',
  'cch=',
  'telemetry',
  'attribution',
  'session-meta',
])

const SDK_INTRO_FAST_MARKERS = Object.freeze(['claude agent sdk', 'interactive agent', 'software engineering tasks'])

const AGENT_GUIDELINES_FAST_MARKERS = Object.freeze([
  'read_file',
  'edit_file',
  'operational directives',
  'operational guidelines',
  'opencode',
  'session-move',
  'session_move',
  'powered by',
  'codex desktop context',
  'as codex:',
  'no implicit dom',
])

function isPlainObj(value) {
  if (!value || typeof value !== 'object' || Array.isArray(value)) return false
  const proto = Object.getPrototypeOf(value)
  return proto === Object.prototype || proto === null
}

function escapeRegExp(str) {
  return str.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')
}

function isUserTurn(turn) {
  return isPlainObj(turn) && (!turn.role || turn.role === 'user')
}

function containsAny(lower, markers) {
  for (let i = 0; i < markers.length; i += 1) {
    if (lower.includes(markers[i])) return true
  }
  return false
}

/**
 * Advance up to `maxCodePoints` Unicode scalar values without splitting UTF-16 surrogate pairs.
 */
function advanceCodePoints(str, maxCodePoints) {
  if (maxCodePoints <= 0 || !str) return { index: 0, consumed: 0 }
  const len = str.length
  let idx = 0
  let count = 0
  while (idx < len && count < maxCodePoints) {
    const code = str.charCodeAt(idx)
    if (code >= 0xd800 && code <= 0xdbff && idx + 1 < len) {
      const next = str.charCodeAt(idx + 1)
      if (next >= 0xdc00 && next <= 0xdfff) {
        idx += 2
        count += 1
        continue
      }
    }
    idx += 1
    count += 1
  }
  return { index: idx, consumed: count }
}

function countCodePoints(str) {
  if (!str) return 0
  const len = str.length
  let idx = 0
  let count = 0
  while (idx < len) {
    const code = str.charCodeAt(idx)
    if (code >= 0xd800 && code <= 0xdbff && idx + 1 < len) {
      const next = str.charCodeAt(idx + 1)
      if (next >= 0xdc00 && next <= 0xdfff) {
        idx += 2
        count += 1
        continue
      }
    }
    idx += 1
    count += 1
  }
  return count
}

/**
 * Compute the UTF-16 index in `protectedText` corresponding to `maxOrigChars` Unicode code points
 * in the original text before code-block placeholder substitution. Never slices inside a surrogate pair.
 */
function charLimitAccountingForPlaceholders(protectedText, placeholders, maxOrigChars) {
  if (maxOrigChars <= 0 || !protectedText) return 0
  let origChars = 0
  let pos = 0
  const hasPlaceholders =
    placeholders &&
    (placeholders instanceof Map ? placeholders.size > 0 : Object.keys(placeholders).length > 0) &&
    protectedText.includes(PLACEHOLDER_PREFIX)

  if (hasPlaceholders) {
    CODE_BLOCK_PLACEHOLDER_RE.lastIndex = 0
    for (const match of protectedText.matchAll(CODE_BLOCK_PLACEHOLDER_RE)) {
      const mStart = match.index
      const mEnd = mStart + match[0].length
      if (mStart > pos) {
        const between = protectedText.slice(pos, mStart)
        const remaining = maxOrigChars - origChars
        const step = advanceCodePoints(between, remaining)
        origChars += step.consumed
        if (origChars >= maxOrigChars) {
          return pos + step.index
        }
      }
      const idx = Number.parseInt(match[1], 10)
      const originalBlock =
        placeholders instanceof Map
          ? placeholders.get(idx)
          : Object.hasOwn(placeholders, idx)
            ? placeholders[idx]
            : null
      origChars += countCodePoints(typeof originalBlock === 'string' ? originalBlock : match[0])
      pos = mEnd
      if (origChars >= maxOrigChars) {
        return pos
      }
    }
  }

  if (pos < protectedText.length) {
    const tail = protectedText.slice(pos)
    const remaining = maxOrigChars - origChars
    const step = advanceCodePoints(tail, remaining)
    if (origChars + step.consumed >= maxOrigChars) {
      return pos + step.index
    }
  }
  return protectedText.length
}

/**
 * Replace code blocks with collision-free placeholders (`__PROMPT_SANITIZER_CODE_BLOCK_N__`).
 * Protects fenced ```...``` and ~~~...~~~ blocks; when `includeInline` is true, also protects
 * single-line `` `...` `` spans.
 */
export function protectCodeBlocks(text, { includeInline = false } = {}) {
  if (typeof text !== 'string' || !text) {
    return { text: typeof text === 'string' ? text : '', placeholders: new Map() }
  }
  const hasFence = text.includes('```') || text.includes('~~~')
  if (!hasFence && (!includeInline || !text.includes('`'))) {
    return { text, placeholders: new Map() }
  }

  const reserved = new Set()
  if (text.includes(PLACEHOLDER_PREFIX)) {
    CODE_BLOCK_PLACEHOLDER_RE.lastIndex = 0
    for (const m of text.matchAll(CODE_BLOCK_PLACEHOLDER_RE)) {
      const idx = Number.parseInt(m[1], 10)
      if (Number.isSafeInteger(idx)) reserved.add(idx)
    }
  }

  const placeholders = new Map()
  let next = 0
  const re = includeInline ? FULL_CODE_BLOCK_RE : FENCED_CODE_BLOCK_RE
  re.lastIndex = 0
  const protectedText = text.replace(re, (matched) => {
    while (reserved.has(next)) next += 1
    const id = next
    next += 1
    placeholders.set(id, matched)
    return `${PLACEHOLDER_PREFIX}${id}__`
  })

  return { text: placeholders.size > 0 ? protectedText : text, placeholders }
}

/**
 * Restore code-block placeholders in a single non-recursive pass (immune to `$` replacer sequences).
 */
export function restoreCodeBlocks(text, placeholders) {
  if (typeof text !== 'string' || !text) return typeof text === 'string' ? text : ''
  if (!placeholders) return text
  const isMap = placeholders instanceof Map
  if (isMap && placeholders.size === 0) return text
  if (!text.includes(PLACEHOLDER_PREFIX)) return text

  CODE_BLOCK_PLACEHOLDER_RE.lastIndex = 0
  return text.replace(CODE_BLOCK_PLACEHOLDER_RE, (full, idxStr) => {
    const idx = Number.parseInt(idxStr, 10)
    if (isMap) {
      return placeholders.has(idx) ? placeholders.get(idx) : full
    }
    return Object.hasOwn(placeholders, idx) ? placeholders[idx] : full
  })
}

/**
 * Recursively remove object keys whose string value is literally `"[undefined]"` (Cherry Studio artifact).
 * Copy-on-write, max recursion depth 10.
 */
export function deepCleanUndefined(value, depth = 0) {
  if (depth > 10 || value == null || typeof value !== 'object') return value
  if (Array.isArray(value)) {
    let changed = false
    const next = new Array(value.length)
    for (let i = 0; i < value.length; i += 1) {
      const item = value[i]
      const cleaned = deepCleanUndefined(item, depth + 1)
      if (cleaned !== item) changed = true
      next[i] = cleaned
    }
    return changed ? next : value
  }
  if (!isPlainObj(value)) return value

  let changed = false
  const out = {}
  for (const [key, val] of Object.entries(value)) {
    if (val === '[undefined]') {
      changed = true
      continue
    }
    const cleaned = deepCleanUndefined(val, depth + 1)
    if (cleaned !== val) changed = true
    out[key] = cleaned
  }
  return changed ? out : value
}

/**
 * Return true iff `text` is a single-line standalone `x-anthropic-billing-header:` metadata block.
 */
export function isBillingMetadata(text) {
  if (typeof text !== 'string') return false
  const trimmed = text.trim()
  return (
    trimmed.toLowerCase().startsWith('x-anthropic-billing-header:') &&
    !trimmed.includes('\n') &&
    !trimmed.includes('\r')
  )
}

/**
 * True ONLY for explicit `thought: true` blocks (never treats signed non-thought text/functionCall as a thought block).
 */
export function isThoughtPart(part) {
  return isPlainObj(part) && part.thought === true
}

/**
 * True for any part protected by thinking or signature semantics (`thought === true`, `thoughtSignature`, `thought_signature`).
 */
export function isProtectedThoughtPart(part) {
  if (!isPlainObj(part)) return false
  return (
    part.thought === true ||
    (Object.hasOwn(part, 'thoughtSignature') && part.thoughtSignature !== undefined) ||
    (Object.hasOwn(part, 'thought_signature') && part.thought_signature !== undefined)
  )
}

/**
 * Remove standalone billing metadata parts while leaving thought/signed parts untouched. Copy-on-write.
 */
export function dropBillingParts(parts) {
  if (!Array.isArray(parts) || parts.length === 0) {
    return { parts, droppedCount: 0 }
  }
  let droppedCount = 0
  const kept = []
  for (let i = 0; i < parts.length; i += 1) {
    const part = parts[i]
    if (
      isPlainObj(part) &&
      !isProtectedThoughtPart(part) &&
      typeof part.text === 'string' &&
      isBillingMetadata(part.text)
    ) {
      droppedCount += 1
      continue
    }
    kept.push(part)
  }
  return droppedCount > 0 ? { parts: kept, droppedCount } : { parts, droppedCount: 0 }
}

/**
 * Ensure the first explicit `thought: true` part is at index 0. Never hoists signed non-thought parts. Copy-on-write.
 */
export function ensureThoughtBlockFirst(parts) {
  if (!Array.isArray(parts) || parts.length <= 1) {
    return { parts, moved: false }
  }
  const thoughtIdx = parts.findIndex((part) => isThoughtPart(part))
  if (thoughtIdx <= 0) {
    return { parts, moved: false }
  }
  const next = [parts[thoughtIdx], ...parts.slice(0, thoughtIdx), ...parts.slice(thoughtIdx + 1)]
  return { parts: next, moved: true }
}

/**
 * Index of the first `role: "model"` turn in `contents`, or `contents.length` if none exists.
 */
export function firstModelTurn(contents) {
  if (!Array.isArray(contents)) return 0
  for (let i = 0; i < contents.length; i += 1) {
    const turn = contents[i]
    if (isPlainObj(turn) && turn.role === 'model') return i
  }
  return contents.length
}

/**
 * Locate the final text part of the final user turn within `leadingContents` (`contents.slice(0, firstModel)`).
 * Keeping this scan strictly before `firstModel` guarantees KV-cache prefix stability across turn 2+.
 */
export function leadingInjectionBoundary(leadingContents) {
  if (!Array.isArray(leadingContents) || leadingContents.length === 0) {
    return { turnIdx: 0, partIdx: null }
  }
  let fallbackUserTurn = null
  for (let ti = leadingContents.length - 1; ti >= 0; ti -= 1) {
    const turn = leadingContents[ti]
    if (!isUserTurn(turn)) continue
    if (fallbackUserTurn === null) fallbackUserTurn = ti
    if (Array.isArray(turn.parts)) {
      for (let pi = turn.parts.length - 1; pi >= 0; pi -= 1) {
        const part = turn.parts[pi]
        if (isPlainObj(part) && typeof part.text === 'string') {
          return { turnIdx: ti, partIdx: pi }
        }
      }
    }
  }
  return { turnIdx: fallbackUserTurn ?? 0, partIdx: null }
}

/**
 * Resolve the cleaning track (`system` / `anchored` / `content`) for a part inside `contents`.
 */
export function contentPartScope({ isUser, turnIdx, partIdx, firstModel, boundary }) {
  if (!isUser || turnIdx >= firstModel) return PART_SCOPE.CONTENT
  const curTurn = boundary?.turnIdx ?? 0
  const curTextPart = boundary?.partIdx ?? null
  if (turnIdx < curTurn) return PART_SCOPE.SYSTEM
  if (curTextPart !== null && turnIdx === curTurn) {
    if (partIdx < curTextPart) return PART_SCOPE.SYSTEM
    if (partIdx === curTextPart) return PART_SCOPE.ANCHORED
  }
  return PART_SCOPE.CONTENT
}

/**
 * Extract sorted, overlap-merged inner ranges of paired `<system*>` and `<identity*>` tags.
 * Explicitly excludes `<environment*>`, ignores unclosed tags, and ignores tags inside fenced or inline code.
 */
export function extractAnchorRegions(text) {
  if (typeof text !== 'string' || !text.includes('<')) return []
  const lower = text.toLowerCase()
  if (!lower.includes('<system') && !lower.includes('<identity')) return []

  const codeRanges = []
  if (text.includes('```') || text.includes('~~~') || text.includes('`')) {
    FULL_CODE_BLOCK_RE.lastIndex = 0
    for (const m of text.matchAll(FULL_CODE_BLOCK_RE)) {
      codeRanges.push([m.index, m.index + m[0].length])
    }
  }

  let codeCursor = 0
  const isInsideCode = (pos) => {
    while (codeCursor < codeRanges.length && codeRanges[codeCursor][1] <= pos) {
      codeCursor += 1
    }
    return codeCursor < codeRanges.length && pos >= codeRanges[codeCursor][0] && pos < codeRanges[codeCursor][1]
  }

  const stack = []
  const regions = []
  RE_ANCHOR_TAG.lastIndex = 0
  for (const m of text.matchAll(RE_ANCHOR_TAG)) {
    const pos = m.index
    if (isInsideCode(pos)) continue
    const isClosing = m[1] === '/'
    const tag = m[2].toLowerCase()
    if (!isClosing) {
      stack.push({ tag, innerStart: pos + m[0].length })
      continue
    }
    let matchIdx = -1
    for (let i = stack.length - 1; i >= 0; i -= 1) {
      if (stack[i].tag === tag) {
        matchIdx = i
        break
      }
    }
    if (matchIdx === -1) continue
    const opened = stack[matchIdx]
    stack.length = matchIdx
    if (pos >= opened.innerStart) {
      regions.push({ start: opened.innerStart, end: pos, tag: opened.tag })
    }
  }

  if (regions.length === 0) return []
  regions.sort((a, b) => a.start - b.start || b.end - a.end)
  const merged = []
  for (let i = 0; i < regions.length; i += 1) {
    const r = regions[i]
    const last = merged[merged.length - 1]
    if (last && r.start <= last.end) {
      if (r.end > last.end) last.end = r.end
    } else {
      merged.push({ start: r.start, end: r.end, tag: r.tag })
    }
  }
  return merged
}

function mergeRules(targetSet, extra) {
  if (!extra) return
  if (extra instanceof Set || Array.isArray(extra)) {
    for (const rule of extra) {
      if (typeof rule === 'string' && rule) targetSet.add(rule)
    }
  }
}

function invokeTextCallback(fn, text, ctx, rulesApplied) {
  if (typeof fn !== 'function') return text
  const res = fn(text, ctx)
  if (typeof res === 'string') return res
  if (res && typeof res === 'object' && typeof res.text === 'string') {
    mergeRules(rulesApplied, res.rulesApplied)
    return res.text
  }
  return text
}

/**
 * Anchored-track processor: apply `stripPipelineMarkers` and `normalizeSystemIdentity` strictly inside
 * paired `<system*>` / `<identity*>` tags while preserving all surrounding user prose verbatim.
 */
export function normalizeAnchoredRegions(
  text,
  { stripPipelineMarkers: stripFn = null, normalizeSystemIdentity: normalizeFn = null, ctx = {} } = {},
) {
  if (typeof text !== 'string' || !text || (!stripFn && !normalizeFn)) {
    return { text: typeof text === 'string' ? text : '', changed: false, rulesApplied: [] }
  }
  const regions = extractAnchorRegions(text)
  if (regions.length === 0) {
    return { text, changed: false, rulesApplied: [] }
  }

  const rulesApplied = new Set()
  let out = text
  let changed = false
  for (let i = regions.length - 1; i >= 0; i -= 1) {
    const { start, end, tag } = regions[i]
    const inner = out.slice(start, end)
    const regionCtx = { ...ctx, anchorTag: tag }
    let current = inner
    if (stripFn) current = invokeTextCallback(stripFn, current, regionCtx, rulesApplied)
    if (normalizeFn) current = invokeTextCallback(normalizeFn, current, regionCtx, rulesApplied)
    if (current !== inner) {
      out = out.slice(0, start) + current + out.slice(end)
      changed = true
    }
  }

  return { text: changed ? out : text, changed, rulesApplied: [...rulesApplied] }
}

/**
 * Strip lines carrying BOTH `cc_version=` and `cch=` even without a leading `x-` header name.
 */
function stripBareCcVersionCchLines(segment) {
  const lower = segment.toLowerCase()
  if (!lower.includes('cc_version=') || !lower.includes('cch=')) return segment
  const lines = segment.split('\n')
  let removed = false
  const kept = []
  for (let i = 0; i < lines.length; i += 1) {
    const lineLower = lines[i].toLowerCase()
    if (lineLower.includes('cc_version=') && lineLower.includes('cch=')) {
      removed = true
      continue
    }
    kept.push(lines[i])
  }
  return removed ? kept.join('\n') : segment
}

/**
 * ReDoS-safe CTF & security policy stripper.
 * Computes the last valid terminator position before running the lazy regex so unterminated
 * `IMPORTANT: Assist with security testing` blocks are rejected in strict O(N).
 */
function applyCtfPolicyStrip(protectedText, stripCtfPolicy) {
  if (!stripCtfPolicy) return protectedText
  const lower = protectedText.toLowerCase()
  const firstOpen = lower.indexOf('security testing')
  if (firstOpen === -1) return protectedText

  let maxEnd = -1
  RE_HARNESS_LINE_TERMINATOR.lastIndex = firstOpen
  for (const m of protectedText.matchAll(RE_HARNESS_LINE_TERMINATOR)) {
    const end = m.index + m[0].length
    if (end > maxEnd) maxEnd = end
  }
  if (stripCtfPolicy !== 'harness_only') {
    RE_DEFENSIVE_USE_CASES.lastIndex = firstOpen
    for (const m of protectedText.matchAll(RE_DEFENSIVE_USE_CASES)) {
      let end = m.index + m[0].length
      while (end < protectedText.length && (protectedText[end] === ' ' || protectedText[end] === '\t')) end += 1
      if (protectedText[end] === '.') end += 1
      if (end > maxEnd) maxEnd = end
    }
  }
  if (maxEnd <= firstOpen) return protectedText

  const prefix = protectedText.slice(0, maxEnd)
  const suffix = protectedText.slice(maxEnd)
  RE_SECURITY_CTF_POLICY.lastIndex = 0
  const replacedPrefix = prefix.replace(RE_SECURITY_CTF_POLICY, (matched, offset) => {
    if (RE_ENDS_WITH_HARNESS.test(matched)) {
      return offset === 0 ? '# Harness' : '\n\n# Harness'
    }
    if (stripCtfPolicy === 'harness_only') {
      const afterMatch = protectedText.slice(offset + matched.length)
      return RE_FOLLOWED_BY_HARNESS.test(afterMatch) ? '' : matched
    }
    return ''
  })
  return replacedPrefix === prefix ? protectedText : replacedPrefix + suffix
}

/**
 * Header-track WAF text sanitizer: strips high-risk billing/telemetry headers, Claude Agent SDK intros,
 * CTF security policy blocks, and applies semantic equivalent rewrites (#3965/#3969/#3975/#3982/#3983)
 * plus Pi agent `codemode` -> `codem0de` within the remaining 20,000-char request budget.
 *
 * Multi-line fenced code blocks (``` / ~~~) are protected; inline backticks are intentionally exposed
 * so inline trigger tokens like `` `tools.opencode.session-move` `` and `` `codemode` `` are neutralized.
 */
export function cleanWafHeaderText(
  text,
  {
    codemodeBudgetRef = null,
    preserveLayout = false,
    stripBillingHeaders = true,
    stripSdkIntroLines = true,
    stripCtfPolicy = true,
    rewriteAgentGuidelines = true,
    rewriteCodemode = true,
  } = {},
) {
  if (typeof text !== 'string' || !text) {
    return { text: typeof text === 'string' ? text : '', changed: false, rulesApplied: [] }
  }

  // Consume Pi codemode 20k budget across every scanned part regardless of match
  const budget = rewriteCodemode
    ? codemodeBudgetRef
      ? Math.max(0, Number(codemodeBudgetRef.remaining) || 0)
      : PI_CODEMODE_SCAN_MAX_CHARS
    : 0
  if (rewriteCodemode && codemodeBudgetRef && budget > 0) {
    const { consumed } = advanceCodePoints(text, budget)
    codemodeBudgetRef.remaining = Math.max(0, budget - consumed)
  }

  let hasCodemodeInBudget = false
  if (rewriteCodemode && budget > 0) {
    const prefixEnd = advanceCodePoints(text, budget + 8).index
    hasCodemodeInBudget = prefixEnd > 0 && text.slice(0, prefixEnd).toLowerCase().includes('codemode')
  }

  // Fast-path short-circuit when no enabled rule can possibly match
  if (
    !stripBillingHeaders &&
    !stripSdkIntroLines &&
    !stripCtfPolicy &&
    !rewriteAgentGuidelines &&
    !hasCodemodeInBudget
  ) {
    return { text, changed: false, rulesApplied: [] }
  }

  const lower = text.toLowerCase()
  const hasSuspect =
    hasCodemodeInBudget ||
    (stripBillingHeaders && containsAny(lower, BILLING_FAST_MARKERS)) ||
    (stripSdkIntroLines && containsAny(lower, SDK_INTRO_FAST_MARKERS)) ||
    (Boolean(stripCtfPolicy) && lower.includes('security testing')) ||
    (rewriteAgentGuidelines && containsAny(lower, AGENT_GUIDELINES_FAST_MARKERS))

  if (!hasSuspect) {
    return { text, changed: false, rulesApplied: [] }
  }

  // Step 1: Protect multi-line fenced code blocks only (inline backticks remain exposed)
  const { text: protectedText, placeholders } = protectCodeBlocks(text, { includeInline: false })
  let current = protectedText
  const rulesApplied = new Set()

  // Step 2: Strip billing/telemetry pseudo-headers
  if (stripBillingHeaders) {
    const before = current
    RE_BILLING_HEADER_LINE.lastIndex = 0
    current = current.replace(RE_BILLING_HEADER_LINE, '')
    RE_CC_TELEMETRY_HEADER_LINE.lastIndex = 0
    current = current.replace(RE_CC_TELEMETRY_HEADER_LINE, '')
    RE_VENDOR_META_HEADER_LINE.lastIndex = 0
    current = current.replace(RE_VENDOR_META_HEADER_LINE, '')
    RE_MID_ANTHROPIC_BILLING_HEADER.lastIndex = 0
    current = current.replace(RE_MID_ANTHROPIC_BILLING_HEADER, '')
    current = stripBareCcVersionCchLines(current)
    if (current !== before) rulesApplied.add('waf_billing_header')
  }

  // Step 2b: Strip Claude Agent SDK intro lines
  if (stripSdkIntroLines) {
    RE_SDK_INTRO_LINES.lastIndex = 0
    const next = current.replace(RE_SDK_INTRO_LINES, '')
    if (next !== current) {
      current = next
      rulesApplied.add('waf_sdk_intro')
    }
  }

  // Step 3: Strip CTF & security policy block (#3781)
  if (stripCtfPolicy) {
    const next = applyCtfPolicyStrip(current, stripCtfPolicy)
    if (next !== current) {
      current = next
      rulesApplied.add('waf_ctf_policy')
    }
  }

  // Step 3.5 & 3.55: Semantic equivalent rewrites (#3965, #3969, #3975, #3982, #3983)
  if (rewriteAgentGuidelines) {
    RE_AGENT_TOOL_GUIDELINES.lastIndex = 0
    const nextGuidelines = current.replace(RE_AGENT_TOOL_GUIDELINES, (matched) => {
      const mLower = matched.toLowerCase()
      if (mLower.includes('prefer')) return 'Prefer read file, edit file, and write file over cat/sed'
      if (mLower.includes('always')) return 'Always read file before edit file'
      if (mLower.includes('call')) return 'call read file on its SKILL.md'
      if (mLower.includes('operational')) return 'Model operational guidelines'
      if (mLower.includes('session')) return 'tools.opencode.session_relocate'
      return matched
    })
    if (nextGuidelines !== current) {
      current = nextGuidelines
      rulesApplied.add('waf_agent_tool_guidelines')
    }

    const beforeWorkBuddy = current
    RE_WORKBUDDY_POWERED_BY.lastIndex = 0
    current = current.replace(RE_WORKBUDDY_POWERED_BY, (_full, model, cr) => `Selected model: ${model}${cr}`)
    RE_CODEX_DESKTOP_CONTEXT.lastIndex = 0
    current = current.replace(RE_CODEX_DESKTOP_CONTEXT, (_full, cr) => `# Desktop application context${cr}`)
    RE_CODEX_ROLE_PREFIX.lastIndex = 0
    current = current.replace(RE_CODEX_ROLE_PREFIX, 'as an assistant:')
    if (current !== beforeWorkBuddy) rulesApplied.add('waf_workbuddy_codex')

    RE_DSH_BROWSER_CONTEXT.lastIndex = 0
    const nextDsh = current.replace(
      RE_DSH_BROWSER_CONTEXT,
      'The browser exposes no DOM tree, route list, or page screenshot context',
    )
    if (nextDsh !== current) {
      current = nextDsh
      rulesApplied.add('waf_dsh_browser_context')
    }
  }

  // Step 3.6: Pi agent `codemode` -> `codem0de` strictly within remaining 20k budget
  if (hasCodemodeInBudget) {
    const codemodeLimitIdx = charLimitAccountingForPlaceholders(current, placeholders, budget)
    const scanEnd = codemodeLimitIdx + advanceCodePoints(current.slice(codemodeLimitIdx), 16).index
    const prefix = current.slice(0, scanEnd)
    let codemodeChanged = false
    RE_PI_CODEMODE.lastIndex = 0
    const replacedPrefix = prefix.replace(RE_PI_CODEMODE, (full, p1, p2, offset) => {
      if (offset < codemodeLimitIdx) {
        codemodeChanged = true
        return `${p1}0${p2}`
      }
      return full
    })
    if (codemodeChanged) {
      current = scanEnd < current.length ? replacedPrefix + current.slice(scanEnd) : replacedPrefix
      rulesApplied.add('waf_pi_codemode')
    }
  }

  // Preserve original text verbatim if no rule actually modified anything (avoids whitespace churn on false-positive hits)
  if (current === protectedText) {
    return { text, changed: false, rulesApplied: [] }
  }

  // Step 4: Single-pass code-block restore
  let restored = restoreCodeBlocks(current, placeholders)

  // Step 5: Collapse excessive blank lines unless layout preservation was requested
  if (!preserveLayout) {
    RE_MULTI_NEWLINE.lastIndex = 0
    restored = restored.replace(RE_MULTI_NEWLINE, '\n\n').trim()
  }

  return {
    text: restored === text ? text : restored,
    changed: restored !== text,
    rulesApplied: [...rulesApplied],
  }
}

/**
 * Strip pipeline delimiter markers (`--- [SYSTEM_PROMPT_END] ---`, `[SYSTEM_PROMPT_END]`),
 * optional caller-supplied `selfIdentityBlocks`, standalone `x-anthropic-billing-header:` lines,
 * and optional CTF security policy blocks. Code blocks (fenced + inline) are 100% protected.
 */
export function stripPipelineMarkers(
  text,
  { selfIdentityBlocks = [], stripCtfPolicy = true, stripBillingHeaders = true } = {},
) {
  if (typeof text !== 'string' || !text) {
    return { text: typeof text === 'string' ? text : '', changed: false, rulesApplied: [] }
  }

  const lower = text.toLowerCase()
  const hasEndMarker = text.includes('[SYSTEM_PROMPT_END]')
  const activeSelfBlocks = Array.isArray(selfIdentityBlocks)
    ? selfIdentityBlocks.filter((b) => typeof b === 'string' && b.length > 0 && text.includes(b))
    : []
  const hasBilling = stripBillingHeaders && lower.includes('x-anthropic-billing-header')
  const hasCtf = Boolean(stripCtfPolicy) && lower.includes('security testing')

  if (!hasEndMarker && activeSelfBlocks.length === 0 && !hasBilling && !hasCtf) {
    return { text, changed: false, rulesApplied: [] }
  }

  const { text: protectedText, placeholders } = protectCodeBlocks(text, { includeInline: true })
  let current = protectedText
  const rulesApplied = new Set()

  if (hasEndMarker) {
    const before = current
    for (const marker of SYSTEM_PROMPT_END_MARKERS) {
      if (current.includes(marker)) {
        current = current.replaceAll(marker, '')
      }
    }
    if (current !== before) rulesApplied.add('waf_pipeline_marker')
  }

  if (activeSelfBlocks.length > 0) {
    const before = current
    for (const block of activeSelfBlocks) {
      if (current.includes(block)) {
        current = current.replaceAll(block, '')
      }
    }
    if (current !== before) rulesApplied.add('waf_self_identity_block')
  }

  if (hasBilling) {
    RE_ANTHROPIC_BILLING_LINE.lastIndex = 0
    const next = current.replace(RE_ANTHROPIC_BILLING_LINE, '')
    if (next !== current) {
      current = next
      rulesApplied.add('waf_billing_header')
    }
  }

  if (hasCtf) {
    const next = applyCtfPolicyStrip(current, stripCtfPolicy)
    if (next !== current) {
      current = next
      rulesApplied.add('waf_ctf_policy')
    }
  }

  if (current === protectedText) {
    return { text, changed: false, rulesApplied: [] }
  }

  let restored = restoreCodeBlocks(current, placeholders)
  RE_MULTI_NEWLINE.lastIndex = 0
  restored = restored.replace(RE_MULTI_NEWLINE, '\n\n').trim()

  return {
    text: restored === text ? text : restored,
    changed: restored !== text,
    rulesApplied: [...rulesApplied],
  }
}

// ============================ Text-Embedded Data URL Handling ============================

function resolveTextDataUrlPolicy({ mode, minChars } = {}) {
  const rawMode = String(mode !== undefined ? mode : (process.env.ABV_TEXT_DATA_URL_MODE ?? ''))
    .trim()
    .toLowerCase()
  if (rawMode === 'keep' || rawMode === 'off' || rawMode === '0' || rawMode === 'false') {
    return null
  }
  const resolvedMode = rawMode === 'omit' || rawMode === 'strip' ? 'omit' : 'attach'

  const rawMin = minChars !== undefined ? minChars : process.env.ABV_TEXT_DATA_URL_MIN_CHARS
  const parsedMin = typeof rawMin === 'number' ? rawMin : Number.parseInt(String(rawMin ?? '').trim(), 10)
  const resolvedMin =
    Number.isFinite(parsedMin) && parsedMin > 0 ? Math.floor(parsedMin) : DEFAULT_TEXT_DATA_URL_MIN_CHARS
  return { mode: resolvedMode, minChars: resolvedMin }
}

function isDataUrlPayloadByte(code) {
  return (
    (code >= 48 && code <= 57) || // 0-9
    (code >= 65 && code <= 90) || // A-Z
    (code >= 97 && code <= 122) || // a-z
    code === 43 || // +
    code === 47 || // /
    code === 61 || // =
    code === 92 || // \
    code === 45 || // -
    code === 95 // _
  )
}

function rewriteTextDataUrls(text, minChars, replaceFn) {
  if (typeof text !== 'string' || text.length < minChars || !RE_BASE64_MARKER.test(text)) {
    return null
  }
  let out = ''
  let last = 0
  let changed = false
  RE_TEXT_DATA_URL_HEADER.lastIndex = 0
  for (const match of text.matchAll(RE_TEXT_DATA_URL_HEADER)) {
    const mStart = match.index
    if (mStart < last) continue
    const start = mStart + match[0].length
    let end = start
    while (end < text.length && isDataUrlPayloadByte(text.charCodeAt(end))) {
      end += 1
    }
    while (end > start && text.charCodeAt(end - 1) === 92) {
      end -= 1
    }
    if (end - start < minChars) continue
    const mime = match[1].replaceAll('\\', '')
    const payload = text.slice(start, end).replaceAll('\\', '')
    out += text.slice(last, mStart) + replaceFn(mime, payload)
    last = end
    changed = true
  }
  if (!changed) return null
  return out + text.slice(last)
}

function omittedDataUrlPlaceholder(mime, payloadLen, reason = '') {
  return `[inline ${mime} data omitted${reason}: ${payloadLen} base64 chars]`
}

function collapseTextDataUrls(text, minChars) {
  return rewriteTextDataUrls(text, minChars, (mime, payload) => omittedDataUrlPlaceholder(mime, payload.length))
}

function collapseDataUrlsInValue(value, minChars) {
  if (typeof value === 'string') {
    const collapsed = collapseTextDataUrls(value, minChars)
    return collapsed !== null ? { value: collapsed, count: 1 } : { value, count: 0 }
  }
  if (Array.isArray(value)) {
    let total = 0
    const next = new Array(value.length)
    for (let i = 0; i < value.length; i += 1) {
      const res = collapseDataUrlsInValue(value[i], minChars)
      total += res.count
      next[i] = res.value
    }
    return total > 0 ? { value: next, count: total } : { value, count: 0 }
  }
  if (isPlainObj(value)) {
    let total = 0
    const out = {}
    for (const [k, v] of Object.entries(value)) {
      const res = collapseDataUrlsInValue(v, minChars)
      total += res.count
      out[k] = res.value
    }
    return total > 0 ? { value: out, count: total } : { value, count: 0 }
  }
  return { value, count: 0 }
}

function isAttachableMime(mime) {
  const m = String(mime || '').toLowerCase()
  return m.startsWith('image/') || m.startsWith('audio/') || m.startsWith('video/') || m === 'application/pdf'
}

function detectMimeFromBytes(bytes) {
  if (
    bytes.length >= 8 &&
    bytes[0] === 0x89 &&
    bytes[1] === 0x50 &&
    bytes[2] === 0x4e &&
    bytes[3] === 0x47 &&
    bytes[4] === 0x0d &&
    bytes[5] === 0x0a &&
    bytes[6] === 0x1a &&
    bytes[7] === 0x0a
  ) {
    return 'image/png'
  }
  if (bytes.length >= 2 && bytes[0] === 0xff && bytes[1] === 0xd8) {
    return 'image/jpeg'
  }
  if (
    bytes.length >= 6 &&
    bytes[0] === 0x47 &&
    bytes[1] === 0x49 &&
    bytes[2] === 0x46 &&
    bytes[3] === 0x38 &&
    (bytes[4] === 0x37 || bytes[4] === 0x39) &&
    bytes[5] === 0x61
  ) {
    return 'image/gif'
  }
  if (
    bytes.length >= 12 &&
    bytes[0] === 0x52 &&
    bytes[1] === 0x49 &&
    bytes[2] === 0x46 &&
    bytes[3] === 0x46 &&
    bytes[8] === 0x57 &&
    bytes[9] === 0x45 &&
    bytes[10] === 0x42 &&
    bytes[11] === 0x50
  ) {
    return 'image/webp'
  }
  if (bytes.length >= 2 && bytes[0] === 0x42 && bytes[1] === 0x4d) {
    return 'image/bmp'
  }
  if (
    bytes.length >= 5 &&
    bytes[0] === 0x25 &&
    bytes[1] === 0x50 &&
    bytes[2] === 0x44 &&
    bytes[3] === 0x46 &&
    bytes[4] === 0x2d
  ) {
    return 'application/pdf'
  }
  if (bytes.length >= 12) {
    const ftyp = bytes.subarray(4, 12).toString('ascii')
    if (ftyp === 'ftypheic' || ftyp === 'ftypmif1' || ftyp === 'ftypheix') {
      return 'image/heic'
    }
  }
  return null
}

function validateAndSanitizeInlineData(declaredMime, payload) {
  const trimmed = String(payload || '').trim()
  if (!trimmed) return null
  const sanitized = /\s/.test(trimmed) ? trimmed.replace(/\s+/g, '') : trimmed
  if (!sanitized || sanitized.length % 4 === 1) return null

  let standardB64 = sanitized
  if (RE_STD_BASE64.test(sanitized)) {
    if (sanitized.length % 4 !== 0) {
      standardB64 = sanitized + '='.repeat(4 - (sanitized.length % 4))
    }
  } else if (RE_URL_BASE64.test(sanitized)) {
    standardB64 = sanitized.replaceAll('-', '+').replaceAll('_', '/')
    if (standardB64.length % 4 !== 0) {
      standardB64 += '='.repeat(4 - (standardB64.length % 4))
    }
  } else {
    return null
  }

  let decoded
  try {
    decoded = Buffer.from(standardB64, 'base64')
  } catch {
    return null
  }
  if (!decoded || decoded.length === 0) return null

  const declared = String(declaredMime || '')
    .trim()
    .toLowerCase()
  const isAudioOrVideo = declared.startsWith('audio/') || declared.startsWith('video/')
  if (!isAudioOrVideo && (sanitized.length < 8 || decoded.length < 8)) {
    return null
  }

  const inferred = detectMimeFromBytes(decoded)
  let finalMime = null
  if (declared.startsWith('image/')) {
    if (!inferred || !inferred.startsWith('image/')) return null
    finalMime = inferred
  } else if (declared === 'application/pdf') {
    if (inferred !== 'application/pdf') return null
    finalMime = 'application/pdf'
  } else if (declared && (isAudioOrVideo || declared.startsWith('application/'))) {
    finalMime = declared
  } else if (!declared && inferred) {
    finalMime = inferred
  } else {
    return null
  }

  if (finalMime === 'image/jpg') finalMime = 'image/jpeg'

  if (finalMime === 'image/png') {
    if (decoded.length < 50 || !decoded.includes(PNG_IEND)) return null
  } else if (finalMime === 'image/jpeg') {
    if (decoded.length < 64 || !decoded.includes(JPEG_EOI)) return null
  } else if (finalMime === 'image/gif') {
    if (decoded.length < 32) return null
    const tailStart = Math.max(0, decoded.length - 64)
    let hasTrailer = false
    for (let i = decoded.length - 1; i >= tailStart; i -= 1) {
      if (decoded[i] === 0x3b) {
        hasTrailer = true
        break
      }
    }
    if (!hasTrailer) return null
  } else if (finalMime === 'image/webp') {
    if (decoded.length < 30) return null
  } else if (finalMime === 'image/heic') {
    if (decoded.length < 64) return null
  } else if (finalMime === 'image/bmp') {
    // Raw BMP cannot be transcoded without an external image codec; fold cleanly
    return null
  }

  return { mimeType: finalMime, data: standardB64 }
}

function collapsePartDataUrls(part, minChars) {
  if (!isPlainObj(part) || isProtectedThoughtPart(part)) {
    return { part, count: 0 }
  }
  let count = 0
  let nextPart = part
  if (typeof part.text === 'string') {
    const collapsed = collapseTextDataUrls(part.text, minChars)
    if (collapsed !== null) {
      nextPart = { ...nextPart, text: collapsed }
      count += 1
    }
  }
  for (const key of ['functionResponse', 'function_response']) {
    if (Object.hasOwn(nextPart, key) && nextPart[key] != null) {
      const res = collapseDataUrlsInValue(nextPart[key], minChars)
      if (res.count > 0) {
        nextPart = { ...nextPart, [key]: res.value }
        count += res.count
      }
    }
  }
  return { part: nextPart, count }
}

/**
 * Protocol-agnostic text-embedded base64 data URL extractor/folder (SSOT shared by Gemini, Anthropic,
 * OpenAI Chat, and OpenAI Responses). Respects `ABV_TEXT_DATA_URL_MODE` (`attach` | `omit` | `keep`)
 * and `ABV_TEXT_DATA_URL_MIN_CHARS` (default 8192). Pass a per-request `state = { attached: new Map(), attachedChars: 0 }`
 * to share deduplication and attachment limits across messages in one request.
 */
export function extractTextDataUrls(text, { mode, minChars, attachable = true, state = null, allowMime = null } = {}) {
  if (typeof text !== 'string' || !text) {
    return { text: typeof text === 'string' ? text : '', changed: false, media: [] }
  }
  const policy = resolveTextDataUrlPolicy({ mode, minChars })
  if (!policy) {
    return { text, changed: false, media: [] }
  }
  if (!attachable || policy.mode === 'omit') {
    const collapsed = collapseTextDataUrls(text, policy.minChars)
    return collapsed !== null ? { text: collapsed, changed: true, media: [] } : { text, changed: false, media: [] }
  }

  const tracker =
    state && state.attached instanceof Map
      ? state
      : {
          attached: new Map(),
          attachedChars: 0,
        }
  const media = []
  const rewritten = rewriteTextDataUrls(text, policy.minChars, (mime, payload) => {
    if (tracker.attached.has(payload)) {
      return `[inline ${mime} data attached as media #${tracker.attached.get(payload)}]`
    }
    if (!isAttachableMime(mime) || (typeof allowMime === 'function' && !allowMime(mime))) {
      return omittedDataUrlPlaceholder(mime, payload.length)
    }
    if (
      tracker.attached.size >= MAX_TEXT_DATA_URL_ATTACHMENTS ||
      tracker.attachedChars + payload.length > MAX_TEXT_DATA_URL_ATTACHED_CHARS
    ) {
      return omittedDataUrlPlaceholder(mime, payload.length, ' (attachment limit reached)')
    }
    const validated = validateAndSanitizeInlineData(mime, payload)
    if (!validated) {
      return omittedDataUrlPlaceholder(mime, payload.length, ' (invalid or corrupted)')
    }
    if (typeof allowMime === 'function' && !allowMime(validated.mimeType)) {
      return omittedDataUrlPlaceholder(mime, payload.length)
    }
    const mediaNo = tracker.attached.size + 1
    tracker.attached.set(payload, mediaNo)
    tracker.attachedChars += payload.length
    media.push({ mimeType: validated.mimeType, data: validated.data })
    return `[inline ${mime} data attached as media #${mediaNo}]`
  })

  if (rewritten === null) {
    return { text, changed: false, media: [] }
  }
  return { text: rewritten, changed: true, media }
}

/**
 * Recursively fold text-embedded base64 data URLs inside any JSON value (e.g. tool outputs / system blocks)
 * into compact length placeholders while honoring `ABV_TEXT_DATA_URL_MODE` & `ABV_TEXT_DATA_URL_MIN_CHARS`. Copy-on-write.
 */
export function collapseTextDataUrlsInValue(value, { mode, minChars } = {}) {
  const policy = resolveTextDataUrlPolicy({ mode, minChars })
  if (!policy) return { value, changed: false, count: 0 }
  const res = collapseDataUrlsInValue(value, policy.minChars)
  return { value: res.value, changed: res.count > 0, count: res.count }
}

/**
 * Lift valid text-embedded base64 media data URLs in user turns into deduplicated `inlineData` parts
 * (up to 16 attachments / 15 MB) and fold invalid, over-limit, or non-attachable locations
 * (`systemInstruction`, `model` turns, `functionResponse`) into compact length placeholders. Copy-on-write.
 */
export function processTextDataUrls(body, { mode, minChars } = {}) {
  if (!isPlainObj(body)) return { body, changed: false, count: 0 }
  const policy = resolveTextDataUrlPolicy({ mode, minChars })
  if (!policy) return { body, changed: false, count: 0 }

  let totalCount = 0
  let nextBody = body

  for (const sysKey of ['systemInstruction', 'system_instruction']) {
    const sys = nextBody[sysKey]
    if (typeof sys === 'string') {
      const collapsed = collapseTextDataUrls(sys, policy.minChars)
      if (collapsed !== null) {
        nextBody = { ...nextBody, [sysKey]: collapsed }
        totalCount += 1
      }
    } else if (isPlainObj(sys) && Array.isArray(sys.parts)) {
      let sysChanged = false
      const nextParts = sys.parts.map((part) => {
        const res = collapsePartDataUrls(part, policy.minChars)
        if (res.count > 0) {
          sysChanged = true
          totalCount += res.count
        }
        return res.part
      })
      if (sysChanged) {
        nextBody = { ...nextBody, [sysKey]: { ...sys, parts: nextParts } }
      }
    }
  }

  if (Array.isArray(nextBody.contents)) {
    const attachState = { attached: new Map(), attachedChars: 0 }
    let contentsChanged = false
    const nextContents = nextBody.contents.map((turn) => {
      if (!isPlainObj(turn) || !Array.isArray(turn.parts)) return turn
      const isUser = isUserTurn(turn)
      if (!isUser || policy.mode === 'omit') {
        let turnChanged = false
        const nextParts = turn.parts.map((part) => {
          const res = collapsePartDataUrls(part, policy.minChars)
          if (res.count > 0) {
            turnChanged = true
            totalCount += res.count
          }
          return res.part
        })
        if (turnChanged) {
          contentsChanged = true
          return { ...turn, parts: nextParts }
        }
        return turn
      }

      let turnChanged = false
      const rebuilt = []
      for (let i = 0; i < turn.parts.length; i += 1) {
        const part = turn.parts[i]
        if (!isPlainObj(part) || isProtectedThoughtPart(part)) {
          rebuilt.push(part)
          continue
        }
        if (typeof part.text !== 'string') {
          const res = collapsePartDataUrls(part, policy.minChars)
          if (res.count > 0) {
            turnChanged = true
            totalCount += res.count
          }
          rebuilt.push(res.part)
          continue
        }

        const extracted = extractTextDataUrls(part.text, {
          mode: policy.mode,
          minChars: policy.minChars,
          attachable: true,
          state: attachState,
        })

        if (extracted.changed) {
          turnChanged = true
          totalCount += 1
          let updatedPart = { ...part, text: extracted.text }
          for (const key of ['functionResponse', 'function_response']) {
            if (Object.hasOwn(updatedPart, key) && updatedPart[key] != null) {
              const res = collapseDataUrlsInValue(updatedPart[key], policy.minChars)
              if (res.count > 0) {
                updatedPart = { ...updatedPart, [key]: res.value }
                totalCount += res.count
              }
            }
          }
          rebuilt.push(updatedPart)
          for (const mediaItem of extracted.media) {
            rebuilt.push({ inlineData: { mimeType: mediaItem.mimeType, data: mediaItem.data } })
          }
        } else {
          const res = collapsePartDataUrls(part, policy.minChars)
          if (res.count > 0) {
            turnChanged = true
            totalCount += res.count
          }
          rebuilt.push(res.part)
        }
      }
      if (turnChanged) {
        contentsChanged = true
        return { ...turn, parts: rebuilt }
      }
      return turn
    })

    if (contentsChanged) {
      nextBody = { ...nextBody, contents: nextContents }
    }
  }

  return { body: nextBody, changed: totalCount > 0, count: totalCount }
}

// ============================ Pluggable Identity / Brand / Dedupe Helpers ============================

function isAsciiDigit(code) {
  return code >= 48 && code <= 57
}

function isSentenceDelimiter(text, idx, ch) {
  if (ch === '!' || ch === '?' || ch === '。' || ch === '！' || ch === '？' || ch === '\n' || ch === '\r') {
    return true
  }
  if (ch === '.') {
    const prevIsDigit = idx > 0 && isAsciiDigit(text.charCodeAt(idx - 1))
    const nextIsDigit = idx + 1 < text.length && isAsciiDigit(text.charCodeAt(idx + 1))
    return !(prevIsDigit && nextIsDigit)
  }
  return false
}

function isIdentityDeclarationMatch(bridge, tail) {
  if (tail === '?' || tail === '？') return false
  if (!bridge) return true
  const bridgeLower = bridge.toLowerCase()
  for (let i = 0; i < CROSS_CLAUSE_MARKERS.length; i += 1) {
    if (bridgeLower.includes(CROSS_CLAUSE_MARKERS[i])) return false
  }
  return true
}

function matchesStructuredIdentity(text) {
  RE_STRUCTURED_IDENTITY_LINE.lastIndex = 0
  for (const m of text.matchAll(RE_STRUCTURED_IDENTITY_LINE)) {
    if (RE_STRUCTURED_IDENTITY_BODY.test(m[2])) return true
  }
  return false
}

function sentenceIsIdentityDeclaration(sentence, recognizedIdentityPrefixes = []) {
  const trimmed = sentence.trim()
  if (!trimmed) return false

  if (Array.isArray(recognizedIdentityPrefixes)) {
    for (let i = 0; i < recognizedIdentityPrefixes.length; i += 1) {
      const prefix = recognizedIdentityPrefixes[i]
      if (typeof prefix === 'string' && prefix && trimmed.includes(prefix)) return true
    }
  }

  RE_KNOWN_CLIENT_DECLARATION.lastIndex = 0
  if (RE_KNOWN_CLIENT_DECLARATION.test(trimmed)) return true

  if (matchesStructuredIdentity(trimmed)) return true

  RE_IDENTITY_DECLARATION.lastIndex = 0
  for (const m of trimmed.matchAll(RE_IDENTITY_DECLARATION)) {
    if (isIdentityDeclarationMatch(m[1], m[2])) return true
  }

  if (RE_STANDALONE_PROVENANCE_DECLARATION.test(trimmed)) return true

  return false
}

/**
 * Provenance-only competitor brand replacement (#3940/#3941): splits text on sentence delimiters
 * (protecting decimal version numbers like `3.8` / `1.0`) and replaces competitor brand names
 * ONLY inside identity/provenance declaration sentences, preserving technical terms in docs/MEMORY verbatim.
 */
export function replaceBrandsInIdentitySentences(
  text,
  { brandReplacement = 'Google', recognizedIdentityPrefixes = [] } = {},
) {
  if (typeof text !== 'string' || !text || !brandReplacement) {
    return typeof text === 'string' ? text : ''
  }
  if (!RE_COMPETITOR_BRANDS_TEST.test(text)) return text

  let out = ''
  let prev = 0
  let changed = false

  const processSlice = (slice) => {
    if (RE_COMPETITOR_BRANDS_TEST.test(slice) && sentenceIsIdentityDeclaration(slice, recognizedIdentityPrefixes)) {
      RE_COMPETITOR_BRANDS.lastIndex = 0
      const replaced = slice.replace(RE_COMPETITOR_BRANDS, () => brandReplacement)
      if (replaced !== slice) changed = true
      out += replaced
    } else {
      out += slice
    }
  }

  for (let i = 0; i < text.length; i += 1) {
    const ch = text[i]
    if (isSentenceDelimiter(text, i, ch)) {
      processSlice(text.slice(prev, i + 1))
      prev = i + 1
    }
  }
  if (prev < text.length) {
    processSlice(text.slice(prev))
  }

  return changed ? out : text
}

function hasIdentityFastMarker(text, targetBody) {
  const lower = text.toLowerCase()
  if (targetBody && lower.includes(targetBody.toLowerCase())) return true
  return containsAny(lower, IDENTITY_FAST_MARKERS)
}

function normalizeIdentityCore(protectedText, cfg, rulesApplied) {
  const {
    targetIdentity,
    targetBody,
    appositiveRe,
    competitorBrandReplacement,
    normalizeStructured,
    normalizeBroad,
    normalizeKnownClients,
    normalizeAppositiveComma,
    foldMalformedPunctuation,
  } = cfg

  const canReplaceIdentity = Boolean(targetIdentity)
  const matchesStructured = canReplaceIdentity && normalizeStructured && matchesStructuredIdentity(protectedText)
  let matchesBroad = false
  if (canReplaceIdentity && normalizeBroad) {
    RE_IDENTITY_DECLARATION.lastIndex = 0
    for (const m of protectedText.matchAll(RE_IDENTITY_DECLARATION)) {
      if (isIdentityDeclarationMatch(m[1], m[2])) {
        matchesBroad = true
        break
      }
    }
  }
  RE_KNOWN_CLIENT_DECLARATION.lastIndex = 0
  const matchesKnown = canReplaceIdentity && normalizeKnownClients && RE_KNOWN_CLIENT_DECLARATION.test(protectedText)
  const matchesBrands = Boolean(competitorBrandReplacement) && RE_COMPETITOR_BRANDS_TEST.test(protectedText)
  const hasTargetBody = Boolean(targetBody) && protectedText.includes(targetBody)

  if (!matchesStructured && !matchesBroad && !matchesKnown && !matchesBrands && !hasTargetBody) {
    return protectedText
  }

  let current = protectedText
  const withContinuation = (punct) => `${targetBody}${punct}`

  // 2.0 Structured identity declarations (`- Identity: ...`, `* Role: ...`, `身份：...`)
  if (matchesStructured) {
    RE_STRUCTURED_IDENTITY_LINE.lastIndex = 0
    const next = current.replace(RE_STRUCTURED_IDENTITY_LINE, (full, prefix, body) => {
      if (!RE_STRUCTURED_IDENTITY_BODY.test(body)) return full
      if (body.trim() === targetIdentity) return full
      return `${prefix}${targetIdentity}`
    })
    if (next !== current) {
      current = next
      rulesApplied.add('waf_identity_structured')
    }
  }

  // 2.1 Broad attribution declarations (question & cross-clause guarded)
  if (canReplaceIdentity && normalizeBroad) {
    RE_IDENTITY_DECLARATION.lastIndex = 0
    const next = current.replace(RE_IDENTITY_DECLARATION, (full, bridge, tail) => {
      if (!isIdentityDeclarationMatch(bridge, tail)) return full
      const replacement = tail === ',' || tail === '，' ? withContinuation(tail) : targetIdentity
      return full === replacement ? full : replacement
    })
    if (next !== current) {
      current = next
      rulesApplied.add('waf_identity_broad')
    }
  }

  // 2.2 Known third-party CLI / harness declarations
  if (canReplaceIdentity && normalizeKnownClients) {
    RE_KNOWN_CLIENT_DECLARATION.lastIndex = 0
    const next = current.replace(RE_KNOWN_CLIENT_DECLARATION, (full, tail) => {
      const replacement = tail === ',' || tail === '，' ? withContinuation(tail) : targetIdentity
      return full === replacement ? full : replacement
    })
    if (next !== current) {
      current = next
      rulesApplied.add('waf_identity_known_client')
    }
  }

  // 2.3 Provenance-only competitor brand replacement (#3940/#3941)
  if (competitorBrandReplacement) {
    const next = replaceBrandsInIdentitySentences(current, {
      brandReplacement: competitorBrandReplacement,
      recognizedIdentityPrefixes: targetBody ? [targetBody] : [],
    })
    if (next !== current) {
      current = next
      rulesApplied.add('waf_competitor_brand')
    }
  }

  // 2.2b Appositive comma normalization (#3902): `Target, a harness.` -> `Target. a harness.`
  if (normalizeAppositiveComma && appositiveRe) {
    appositiveRe.lastIndex = 0
    const next = current.replace(appositiveRe, (full, bodyMatch, _dot, _comma, space, nextWord) => {
      if (SAFE_APPOSITIVE_CONTINUATIONS.has(nextWord.toLowerCase())) return full
      return `${bodyMatch}.${space}${nextWord}`
    })
    if (next !== current) {
      current = next
      rulesApplied.add('waf_appositive_comma')
    }
  }

  // 2.4 Malformed compound punctuation folding (#3915): `.,` / `. ,` / `。，` -> `. `
  if (
    foldMalformedPunctuation &&
    (matchesStructured || matchesBroad || matchesKnown || matchesBrands || hasTargetBody)
  ) {
    RE_MALFORMED_PUNCTUATION.lastIndex = 0
    const next = current.replace(RE_MALFORMED_PUNCTUATION, (full, _dot, _comma, offset, source) => {
      const nextIdx = offset + full.length
      if (nextIdx >= source.length || source[nextIdx] === '\n' || source[nextIdx] === '\r') {
        return '.'
      }
      return '. '
    })
    if (next !== current) {
      current = next
      rulesApplied.add('waf_malformed_punctuation')
    }
  }

  return current
}

/**
 * Single-pass linear-time XML stack scanner that runs `normalizeIdentityCore` inside paired `<tag>...</tag>`
 * blocks without any backtracking on unclosed tags. Code blocks are already protected in `protectedText`.
 */
function normalizeXmlInnerPass(protectedText, cfg, rulesApplied) {
  if (!protectedText.includes('<')) return protectedText
  const stack = [{ tag: '', openTag: '', chunks: [], depth: 0 }]
  let cursor = 0
  let evalBudget = 64

  RE_XML_TAG_SCANNER.lastIndex = 0
  for (const m of protectedText.matchAll(RE_XML_TAG_SCANNER)) {
    const mStart = m.index
    if (mStart > cursor) {
      stack[stack.length - 1].chunks.push(protectedText.slice(cursor, mStart))
    }
    cursor = mStart + m[0].length

    const isClosing = m[1] === '/'
    const nameLower = m[2].toLowerCase()
    if (!isClosing) {
      stack.push({ tag: nameLower, openTag: m[0], chunks: [], depth: stack.length })
      continue
    }

    let matchIdx = -1
    for (let i = stack.length - 1; i >= 1; i -= 1) {
      if (stack[i].tag === nameLower) {
        matchIdx = i
        break
      }
    }
    if (matchIdx === -1) {
      stack[stack.length - 1].chunks.push(m[0])
      continue
    }

    // Flatten any unclosed inner tags back into the matched opening frame verbatim
    for (let k = matchIdx + 1; k < stack.length; k += 1) {
      stack[matchIdx].chunks.push(stack[k].openTag)
      for (const piece of stack[k].chunks) stack[matchIdx].chunks.push(piece)
    }
    stack.length = matchIdx + 1

    const frame = stack.pop()
    const inner = frame.chunks.join('')
    let nextInner = inner
    if (evalBudget > 0 && frame.depth <= 8 && inner && hasIdentityFastMarker(inner, cfg.targetBody)) {
      evalBudget -= 1
      nextInner = normalizeIdentityCore(inner, cfg, rulesApplied)
    }
    stack[stack.length - 1].chunks.push(frame.openTag + nextInner + m[0])
  }

  if (cursor < protectedText.length) {
    stack[stack.length - 1].chunks.push(protectedText.slice(cursor))
  }
  while (stack.length > 1) {
    const unclosed = stack.pop()
    const parent = stack[stack.length - 1]
    parent.chunks.push(unclosed.openTag)
    for (const piece of unclosed.chunks) parent.chunks.push(piece)
  }

  return stack[0].chunks.join('')
}

/**
 * Pluggable System-track identity & competitor-brand normalizer.
 * NEVER injects any default Antigravity identity: callers must explicitly provide `targetIdentity`
 * and/or `competitorBrandReplacement`. Code blocks (fenced + inline) are 100% exempt.
 */
export function normalizeTextIdentityWith(
  text,
  {
    targetIdentity = '',
    competitorBrandReplacement = '',
    normalizeStructured = true,
    normalizeBroad = true,
    normalizeKnownClients = true,
    normalizeAppositiveComma = true,
    foldMalformedPunctuation = true,
    includeXmlInner = true,
  } = {},
) {
  if (typeof text !== 'string' || !text || (!targetIdentity && !competitorBrandReplacement)) {
    return { text: typeof text === 'string' ? text : '', changed: false, rulesApplied: [] }
  }

  const targetBody = typeof targetIdentity === 'string' ? targetIdentity.replace(/\.$/, '') : ''
  if (!hasIdentityFastMarker(text, targetBody)) {
    return { text, changed: false, rulesApplied: [] }
  }

  const appositiveRe =
    normalizeAppositiveComma && targetBody
      ? new RegExp(`(${escapeRegExp(targetBody)})(\\.?)(,)([ \\t]+)([A-Za-z_][\\w'-]*)`, 'gi')
      : null

  const cfg = {
    targetIdentity,
    targetBody,
    appositiveRe,
    competitorBrandReplacement,
    normalizeStructured,
    normalizeBroad,
    normalizeKnownClients,
    normalizeAppositiveComma,
    foldMalformedPunctuation,
  }

  const rulesApplied = new Set()
  const { text: protectedText, placeholders } = protectCodeBlocks(text, { includeInline: true })
  let current = normalizeIdentityCore(protectedText, cfg, rulesApplied)
  if (includeXmlInner && current.includes('<')) {
    current = normalizeXmlInnerPass(current, cfg, rulesApplied)
  }

  if (current === protectedText) {
    return { text, changed: false, rulesApplied: [] }
  }

  const restored = restoreCodeBlocks(current, placeholders)
  return {
    text: restored === text ? text : restored,
    changed: restored !== text,
    rulesApplied: [...rulesApplied],
  }
}

/**
 * Deduplicate repeated occurrences of a caller-configured `targetIdentity` across `systemInstruction.parts`.
 * Keeps the first occurrence, removes duplicates (dropping prefix-only structured lines like `- Identity:`),
 * protects fenced/inline code blocks and thought/signed parts, and prunes parts emptied by deduplication.
 * No-op when `targetIdentity` is empty. Copy-on-write.
 */
export function dedupeIdentityInParts(parts, { targetIdentity = '' } = {}) {
  if (!Array.isArray(parts) || parts.length === 0 || typeof targetIdentity !== 'string' || !targetIdentity) {
    return { parts, changedCount: 0 }
  }
  const body = targetIdentity.replace(/\.$/, '')
  if (!body) return { parts, changedCount: 0 }

  const sentenceRe = new RegExp(`${escapeRegExp(body)}(?:[.,，。!?！？;；])?`, 'g')
  let seen = false
  let changedCount = 0
  let anyModified = false
  const nextParts = []

  for (let i = 0; i < parts.length; i += 1) {
    const part = parts[i]
    if (!isPlainObj(part) || isProtectedThoughtPart(part) || typeof part.text !== 'string') {
      nextParts.push(part)
      continue
    }
    if (!part.text.includes(body)) {
      nextParts.push(part)
      continue
    }

    const { text: protectedText, placeholders } = protectCodeBlocks(part.text, { includeInline: true })
    let out = ''
    let last = 0
    let localChanged = false

    sentenceRe.lastIndex = 0
    for (const m of protectedText.matchAll(sentenceRe)) {
      const mStart = m.index
      const mEnd = mStart + m[0].length
      if (mStart < last) continue
      if (!seen) {
        seen = true
        continue
      }

      const lineStart = mStart > 0 ? protectedText.lastIndexOf('\n', mStart - 1) + 1 : 0
      const nlAfter = protectedText.indexOf('\n', mEnd)
      const lineEnd = nlAfter === -1 ? protectedText.length : nlAfter
      const before = protectedText.slice(lineStart, mStart)
      const after = protectedText.slice(mEnd, lineEnd)
      const trimmedRemainder = `${before}${after}`.trim()
      const onlyPrefix = !trimmedRemainder || RE_STRUCTURED_IDENTITY_PREFIX_ONLY.test(trimmedRemainder)

      if (onlyPrefix && lineStart >= last) {
        out += protectedText.slice(last, lineStart)
        last = lineEnd < protectedText.length ? lineEnd + 1 : lineEnd
      } else {
        out += protectedText.slice(last, mStart)
        last = mEnd
        while (last < protectedText.length && (protectedText[last] === ' ' || protectedText[last] === '\t')) {
          last += 1
        }
      }

      localChanged = true
      changedCount += 1
    }

    if (localChanged) {
      anyModified = true
      out += protectedText.slice(last)
      const restored = restoreCodeBlocks(out, placeholders)
      RE_MULTI_NEWLINE.lastIndex = 0
      const normalized = restored.replace(RE_MULTI_NEWLINE, '\n\n').replace(/^[\r\n]+|[\r\n]+$/g, '')
      if (normalized.trim()) {
        nextParts.push({ ...part, text: normalized })
      }
    } else {
      nextParts.push(part)
    }
  }

  return anyModified ? { parts: nextParts, changedCount } : { parts, changedCount: 0 }
}

// ============================ Top-Level Payload Orchestrator ============================

function sanitizeTextForTrack(text, scope, ctx, { headerOpts, codemodeBudgetRef, callbacks, rulesApplied }) {
  let current = text

  if (scope === PART_SCOPE.SYSTEM && callbacks.normalizeClientIdentity) {
    current = invokeTextCallback(callbacks.normalizeClientIdentity, current, ctx, rulesApplied)
  }

  const headerRes = cleanWafHeaderText(current, {
    ...headerOpts,
    codemodeBudgetRef,
  })
  if (headerRes.changed) {
    current = headerRes.text
    mergeRules(rulesApplied, headerRes.rulesApplied)
  }

  if (scope === PART_SCOPE.SYSTEM) {
    if (callbacks.stripPipelineMarkers) {
      current = invokeTextCallback(callbacks.stripPipelineMarkers, current, ctx, rulesApplied)
    }
    if (callbacks.normalizeSystemIdentity) {
      current = invokeTextCallback(callbacks.normalizeSystemIdentity, current, ctx, rulesApplied)
    }
  } else if (scope === PART_SCOPE.ANCHORED) {
    const anchoredRes = normalizeAnchoredRegions(current, {
      stripPipelineMarkers: callbacks.stripPipelineMarkers,
      normalizeSystemIdentity: callbacks.normalizeSystemIdentity,
      ctx,
    })
    if (anchoredRes.changed) {
      current = anchoredRes.text
      mergeRules(rulesApplied, anchoredRes.rulesApplied)
    }
    if (callbacks.normalizeContentPart) {
      current = invokeTextCallback(callbacks.normalizeContentPart, current, ctx, rulesApplied)
    }
  } else if (callbacks.normalizeContentPart) {
    current = invokeTextCallback(callbacks.normalizeContentPart, current, ctx, rulesApplied)
  }

  return current
}

function sanitizePartsArray(
  parts,
  {
    dropBilling = true,
    scopeOf,
    ctxForPart,
    codemodeBudgetRef,
    headerOpts,
    callbacks,
    pruneEmptyParts,
    ensureThoughtFirst,
    rulesApplied,
  },
) {
  if (!Array.isArray(parts) || parts.length === 0) {
    return { parts, changed: false, cleanedCount: 0 }
  }

  let currentParts = parts
  let changed = false
  let cleanedCount = 0

  if (dropBilling && headerOpts.stripBillingHeaders) {
    const dropped = dropBillingParts(currentParts)
    if (dropped.droppedCount > 0) {
      currentParts = dropped.parts
      changed = true
      cleanedCount += dropped.droppedCount
      rulesApplied.add('waf_billing_part_dropped')
    }
  }

  let partsMutated = false
  const mapped = new Array(currentParts.length)
  for (let idx = 0; idx < currentParts.length; idx += 1) {
    const part = currentParts[idx]
    if (!isPlainObj(part) || isProtectedThoughtPart(part) || typeof part.text !== 'string') {
      mapped[idx] = part
      continue
    }
    const scope = scopeOf(idx)
    const ctx = ctxForPart(idx, scope)
    const nextText = sanitizeTextForTrack(part.text, scope, ctx, {
      headerOpts,
      codemodeBudgetRef,
      callbacks,
      rulesApplied,
    })
    if (nextText !== part.text) {
      mapped[idx] = { ...part, text: nextText }
      partsMutated = true
      cleanedCount += 1
    } else {
      mapped[idx] = part
    }
  }
  if (partsMutated) {
    currentParts = mapped
    changed = true
  }

  if (pruneEmptyParts) {
    let pruned = 0
    const retained = []
    for (let i = 0; i < currentParts.length; i += 1) {
      const part = currentParts[i]
      if (isPlainObj(part) && !isProtectedThoughtPart(part) && typeof part.text === 'string' && !part.text.trim()) {
        pruned += 1
        continue
      }
      retained.push(part)
    }
    if (pruned > 0) {
      currentParts = retained
      changed = true
      cleanedCount += pruned
      rulesApplied.add('waf_empty_part_pruned')
    }
  }

  if (ensureThoughtFirst) {
    const reordered = ensureThoughtBlockFirst(currentParts)
    if (reordered.moved) {
      currentParts = reordered.parts
      changed = true
      cleanedCount += 1
      rulesApplied.add('waf_thought_block_first')
    }
  }

  return { parts: currentParts, changed, cleanedCount }
}

function sanitizeGeminiPayloadInner(body, cfg, rulesApplied, scopesTouched) {
  let current = body
  let cleanedCount = 0

  // 0. Text-embedded base64 data URL handling (runs before track indexing)
  if (cfg.processDataUrls) {
    const dataUrlOpts = isPlainObj(cfg.processDataUrls) ? cfg.processDataUrls : {}
    const dataRes = processTextDataUrls(current, dataUrlOpts)
    if (dataRes.changed) {
      current = dataRes.body
      cleanedCount += dataRes.count
      rulesApplied.add('waf_text_data_url')
      scopesTouched.add('data_urls')
    }
  }

  // Request-level 20,000-char codemode window shared by systemInstruction + contents
  const promptCodemodeBudgetRef = { remaining: PI_CODEMODE_SCAN_MAX_CHARS }

  // 1. systemInstruction (and snake_case alias) -> System track
  for (const sysKey of ['systemInstruction', 'system_instruction']) {
    if (!Object.hasOwn(current, sysKey) || current[sysKey] === undefined) continue
    const sys = current[sysKey]

    if (typeof sys === 'string') {
      const ctx = {
        scope: PART_SCOPE.SYSTEM,
        location: 'systemInstruction',
        turnIdx: null,
        partIdx: 0,
        firstModel: null,
        boundary: null,
        isUser: false,
        isLeadingPartInTurn: false,
        isPrecedingUserTurn: false,
        anchorTag: null,
      }
      const nextText = sanitizeTextForTrack(sys, PART_SCOPE.SYSTEM, ctx, {
        headerOpts: cfg.headerOpts,
        codemodeBudgetRef: promptCodemodeBudgetRef,
        callbacks: cfg.callbacks,
        rulesApplied,
      })
      if (cfg.pruneEmptySystemInstruction && !nextText.trim()) {
        const copy = { ...current }
        delete copy[sysKey]
        current = copy
        cleanedCount += 1
        rulesApplied.add('waf_empty_system_pruned')
        scopesTouched.add('systemInstruction')
      } else if (nextText !== sys) {
        current = { ...current, [sysKey]: nextText }
        cleanedCount += 1
        scopesTouched.add('systemInstruction')
      }
    } else if (isPlainObj(sys)) {
      let nextParts = Array.isArray(sys.parts) ? sys.parts : []
      let sysChanged = false

      if (Array.isArray(sys.parts) && sys.parts.length > 0) {
        const partsRes = sanitizePartsArray(sys.parts, {
          dropBilling: true,
          scopeOf: () => PART_SCOPE.SYSTEM,
          ctxForPart: (partIdx, scope) => ({
            scope,
            location: 'systemInstruction',
            turnIdx: null,
            partIdx,
            firstModel: null,
            boundary: null,
            isUser: false,
            isLeadingPartInTurn: false,
            isPrecedingUserTurn: false,
            anchorTag: null,
          }),
          codemodeBudgetRef: promptCodemodeBudgetRef,
          headerOpts: cfg.headerOpts,
          callbacks: cfg.callbacks,
          pruneEmptyParts: cfg.pruneEmptyParts,
          ensureThoughtFirst: cfg.ensureThoughtFirst,
          rulesApplied,
        })
        if (partsRes.changed) {
          nextParts = partsRes.parts
          sysChanged = true
          cleanedCount += partsRes.cleanedCount
        }
        if (cfg.callbacks.dedupeSystemIdentity && nextParts.length > 0) {
          const dedupeRes = cfg.callbacks.dedupeSystemIdentity(nextParts)
          if (Array.isArray(dedupeRes) && dedupeRes !== nextParts) {
            nextParts = dedupeRes
            sysChanged = true
            cleanedCount += 1
            rulesApplied.add('waf_identity_deduped')
          } else if (dedupeRes && typeof dedupeRes === 'object' && Array.isArray(dedupeRes.parts)) {
            const delta = Number(dedupeRes.changedCount) || 0
            if (delta > 0 || dedupeRes.parts !== nextParts) {
              nextParts = dedupeRes.parts
              sysChanged = true
              cleanedCount += delta > 0 ? delta : 1
              rulesApplied.add('waf_identity_deduped')
            }
          }
        }
      }

      if (cfg.pruneEmptySystemInstruction && (!Array.isArray(sys.parts) || nextParts.length === 0)) {
        const copy = { ...current }
        delete copy[sysKey]
        current = copy
        cleanedCount += 1
        rulesApplied.add('waf_empty_system_pruned')
        scopesTouched.add('systemInstruction')
      } else if (sysChanged) {
        current = { ...current, [sysKey]: { ...sys, parts: nextParts } }
        scopesTouched.add('systemInstruction')
      }
    }
  }

  // 2. contents[] -> 3-track scoping with KV-cache-safe boundary before first model turn
  if (Array.isArray(current.contents)) {
    let contentsChanged = false

    // 2a. Pre-drop billing metadata parts across all turns BEFORE freezing track indices
    let preContents = current.contents
    if (cfg.headerOpts.stripBillingHeaders) {
      let anyDropped = false
      const droppedContents = current.contents.map((turn) => {
        if (!isPlainObj(turn) || !Array.isArray(turn.parts)) return turn
        const res = dropBillingParts(turn.parts)
        if (res.droppedCount > 0) {
          anyDropped = true
          cleanedCount += res.droppedCount
          rulesApplied.add('waf_billing_part_dropped')
          return { ...turn, parts: res.parts }
        }
        return turn
      })
      if (anyDropped) {
        preContents = droppedContents
        contentsChanged = true
      }
    }

    // 2b. Freeze firstModel and leadingInjectionBoundary strictly inside preContents.slice(0, firstModel)
    const firstModel = firstModelTurn(preContents)
    const boundary = leadingInjectionBoundary(preContents.slice(0, firstModel))

    const nextContents = []
    let turnsMutated = false
    for (let turnIdx = 0; turnIdx < preContents.length; turnIdx += 1) {
      const turn = preContents[turnIdx]
      if (!isPlainObj(turn) || !Array.isArray(turn.parts)) {
        nextContents.push(turn)
        continue
      }
      const isUser = isUserTurn(turn)
      const partsRes = sanitizePartsArray(turn.parts, {
        dropBilling: false,
        scopeOf: (partIdx) => contentPartScope({ isUser, turnIdx, partIdx, firstModel, boundary }),
        ctxForPart: (partIdx, scope) => ({
          scope,
          location: 'contents',
          turnIdx,
          partIdx,
          firstModel,
          boundary,
          isUser,
          isLeadingPartInTurn:
            isUser &&
            turnIdx < firstModel &&
            turnIdx === boundary.turnIdx &&
            boundary.partIdx !== null &&
            partIdx < boundary.partIdx,
          isPrecedingUserTurn: isUser && turnIdx < firstModel && turnIdx < boundary.turnIdx,
          anchorTag: null,
        }),
        codemodeBudgetRef: promptCodemodeBudgetRef,
        headerOpts: cfg.headerOpts,
        callbacks: cfg.callbacks,
        pruneEmptyParts: cfg.pruneEmptyParts,
        ensureThoughtFirst: cfg.ensureThoughtFirst,
        rulesApplied,
      })

      let nextTurn = turn
      if (partsRes.changed) {
        nextTurn = { ...turn, parts: partsRes.parts }
        turnsMutated = true
        cleanedCount += partsRes.cleanedCount
      }

      if (cfg.pruneEmptyTurns && nextTurn.parts.length === 0) {
        turnsMutated = true
        cleanedCount += 1
        rulesApplied.add('waf_empty_turn_pruned')
        continue
      }
      nextContents.push(nextTurn)
    }

    if (contentsChanged || turnsMutated) {
      current = { ...current, contents: nextContents }
      scopesTouched.add('contents')
    }
  }

  // 3. tools[].functionDeclarations[].description -> Header track + separate 20k codemode budget
  //    NEVER touches `name`, `parameters`, `parametersJsonSchema`, or other schema fields.
  if (cfg.sanitizeToolsDescription && Array.isArray(current.tools)) {
    const toolsCodemodeBudgetRef = { remaining: PI_CODEMODE_SCAN_MAX_CHARS }
    let toolsChanged = false
    const nextTools = current.tools.map((tool) => {
      if (!isPlainObj(tool)) return tool
      let nextTool = tool
      for (const declKey of ['functionDeclarations', 'function_declarations']) {
        const decls = nextTool[declKey]
        if (!Array.isArray(decls)) continue
        let declsChanged = false
        const nextDecls = decls.map((decl) => {
          if (!isPlainObj(decl) || typeof decl.description !== 'string') return decl
          let nextDesc = decl.description
          const headerRes = cleanWafHeaderText(nextDesc, {
            ...cfg.headerOpts,
            codemodeBudgetRef: toolsCodemodeBudgetRef,
          })
          if (headerRes.changed) {
            nextDesc = headerRes.text
            mergeRules(rulesApplied, headerRes.rulesApplied)
          }
          if (cfg.callbacks.rewriteToolDescription) {
            const toolCtx = {
              scope: PART_SCOPE.CONTENT,
              location: 'tools',
              toolName: typeof decl.name === 'string' ? decl.name : '',
              turnIdx: null,
              partIdx: null,
              firstModel: null,
              boundary: null,
              isUser: false,
              isLeadingPartInTurn: false,
              isPrecedingUserTurn: false,
              anchorTag: null,
            }
            nextDesc = invokeTextCallback(cfg.callbacks.rewriteToolDescription, nextDesc, toolCtx, rulesApplied)
          }
          if (nextDesc !== decl.description) {
            declsChanged = true
            cleanedCount += 1
            return { ...decl, description: nextDesc }
          }
          return decl
        })
        if (declsChanged) {
          toolsChanged = true
          nextTool = { ...nextTool, [declKey]: nextDecls }
        }
      }
      return nextTool
    })

    if (toolsChanged) {
      current = { ...current, tools: nextTools }
      scopesTouched.add('tools')
    }
  }

  return { body: current, cleanedCount }
}

/**
 * Top-level WAF 429 Gemini payload sanitizer (supports both top-level bodies and `{ request: { ... } }` envelopes).
 * Pure, deterministic, idempotent, copy-on-write, and completely free of hardcoded Antigravity identity copy.
 */
export function sanitizeGeminiPayload(body, options = {}) {
  if (!isPlainObj(body)) {
    return { body, changed: false, cleanedCount: 0, rulesApplied: [], scopesTouched: [] }
  }

  const {
    cleanUndefined = true,
    processDataUrls = true,
    header: rawHeaderOpts = {},
    sanitizeToolsDescription = true,
    pruneEmptyParts = true,
    pruneEmptyTurns = true,
    pruneEmptySystemInstruction = true,
    ensureThoughtFirst = true,
    callbacks: rawCallbacks = {},
  } = options || {}

  const headerOpts = {
    stripBillingHeaders: rawHeaderOpts?.stripBillingHeaders ?? true,
    stripSdkIntroLines: rawHeaderOpts?.stripSdkIntroLines ?? true,
    stripCtfPolicy: rawHeaderOpts?.stripCtfPolicy ?? true,
    rewriteAgentGuidelines: rawHeaderOpts?.rewriteAgentGuidelines ?? true,
    rewriteCodemode: rawHeaderOpts?.rewriteCodemode ?? true,
  }

  const callbacks = {
    normalizeClientIdentity:
      typeof rawCallbacks?.normalizeClientIdentity === 'function' ? rawCallbacks.normalizeClientIdentity : null,
    stripPipelineMarkers:
      rawCallbacks?.stripPipelineMarkers === false
        ? null
        : typeof rawCallbacks?.stripPipelineMarkers === 'function'
          ? rawCallbacks.stripPipelineMarkers
          : (text) =>
              stripPipelineMarkers(text, {
                selfIdentityBlocks: [],
                stripCtfPolicy: headerOpts.stripCtfPolicy,
                stripBillingHeaders: headerOpts.stripBillingHeaders,
              }),
    normalizeSystemIdentity:
      typeof rawCallbacks?.normalizeSystemIdentity === 'function' ? rawCallbacks.normalizeSystemIdentity : null,
    normalizeContentPart:
      typeof rawCallbacks?.normalizeContentPart === 'function' ? rawCallbacks.normalizeContentPart : null,
    dedupeSystemIdentity:
      typeof rawCallbacks?.dedupeSystemIdentity === 'function' ? rawCallbacks.dedupeSystemIdentity : null,
    rewriteToolDescription:
      typeof rawCallbacks?.rewriteToolDescription === 'function' ? rawCallbacks.rewriteToolDescription : null,
  }

  const cfg = {
    processDataUrls,
    headerOpts,
    sanitizeToolsDescription,
    pruneEmptyParts,
    pruneEmptyTurns,
    pruneEmptySystemInstruction,
    ensureThoughtFirst,
    callbacks,
  }

  const rulesApplied = new Set()
  const scopesTouched = new Set()
  let current = body
  let totalCleaned = 0

  // Step 0: Deep-clean "[undefined]" placeholder keys across the full payload tree
  if (cleanUndefined) {
    const cleaned = deepCleanUndefined(current, 0)
    if (cleaned !== current) {
      current = cleaned
      totalCleaned += 1
      rulesApplied.add('waf_deep_clean_undefined')
      scopesTouched.add('undefined')
    }
  }

  // Wrapped `{ request: { ... } }` envelope support
  if (isPlainObj(current.request)) {
    const innerRes = sanitizeGeminiPayloadInner(current.request, cfg, rulesApplied, scopesTouched)
    if (innerRes.body !== current.request) {
      current = { ...current, request: innerRes.body }
      totalCleaned += innerRes.cleanedCount
    }
  }

  // Top-level payload
  const topRes = sanitizeGeminiPayloadInner(current, cfg, rulesApplied, scopesTouched)
  if (topRes.body !== current) {
    current = topRes.body
    totalCleaned += topRes.cleanedCount
  }

  return {
    body: current,
    changed: current !== body,
    cleanedCount: totalCleaned,
    rulesApplied: [...rulesApplied],
    scopesTouched: [...scopesTouched],
  }
}
