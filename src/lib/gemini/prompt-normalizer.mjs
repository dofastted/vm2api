/**
 * Unified multi-CLI prompt normalization pipeline for the Gemini / CRAGGemini channel (SSOT).
 *
 * Design invariants:
 * - Pure & deterministic: byte-identical output for identical input (preserves prompt cache prefix).
 * - Strictly idempotent: `normalize(normalize(x)) === normalize(x)` (preserves failover & resume digest chains).
 * - Fenced-code-block protected: semantic rules never mutate Markdown ```...``` or ~~~...~~~ blocks.
 * - Minimal semantic diff: neutralizes conflicting third-party CLI identity assertions, stock offensive/dual-use
 *   enumeration parentheticals, cross-vendor billing/telemetry lines, and colliding `agy` official host tags
 *   while preserving user intent, coding rules, safety requirements, and factual brand references.
 * - Copy-on-write: never mutates caller request objects or arrays in place.
 */

import crypto from 'node:crypto'
import { AGY_ACP_ALLOWED_BODY_KEYS, isAcpDecodableTextMime, resolveEffectiveAgyAcpPolicy } from './agy-acp-spec.mjs'
import { isAgyCliRequest, normalizeCragGeminiInboundSystemMode } from './inbound-system-policy.mjs'
import {
  clampEffortToSupported,
  effortFromThinkingBudget,
  isDecodableInlineTextMime,
  normalizeGeminiEffortToken,
  normalizeGeminiMediaMime,
  normalizeInboundEffortSignal,
  resolveGeminiModelFormatProfile,
  thinkingBudgetFromEffort,
} from '../protocol/gemini-model-policy.mjs'
import { getModelEntry } from '../protocol/model-policy.mjs'
import {
  applyCragGeminiReplacementRules,
  applyCragGeminiReplacementRulesDeep,
  compileCragGeminiReplacementRules,
  convertLegacyCragGeminiSystemPromptRules,
} from './replacement-rules.mjs'

export const CRAGGEMINI_PROMPT_NORMALIZATION_MODES = Object.freeze(['auto', 'strict', 'off'])
export const CRAGGEMINI_INBOUND_SYSTEM_PLACEMENTS = Object.freeze(['system', 'user_attachment', 'strip'])
export const MAX_INLINE_TEXT_DECODE_BYTES = 2 * 1024 * 1024

export function normalizeCragGeminiInboundSystemPlacement(value) {
  const raw = String(value ?? '')
    .trim()
    .toLowerCase()
    .replaceAll('_', '-')
  if (raw === 'user-attachment' || raw === 'attachment') {
    return 'user_attachment'
  }
  if (raw === 'strip' || raw === 'remove' || raw === 'drop' || raw === 'none') {
    return 'strip'
  }
  return 'system'
}

export function normalizeCragGeminiPersonaPreset(value) {
  const raw = String(value ?? '')
    .trim()
    .toLowerCase()
    .replaceAll('_', '-')
  if (
    raw === 'zero' ||
    raw === '0' ||
    raw === 'replace' ||
    raw === '0-inject' ||
    raw === '0inject' ||
    raw === 'zero-inject'
  ) {
    return 'zero'
  }
  return 'official_full'
}

const FENCED_CODE_BLOCK_RE = /(?:```[\s\S]*?```|~~~[\s\S]*?~~~)/g
const ANSI_ESCAPE_RE =
  /(?:\x1b\[|\u009b)[0-?]*[ -/]*[@-~]|\x1b(?:\][^\x07\x1b\u009c]*(?:\x07|\x1b\\|\u009c)|[PX^_][\s\S]*?(?:\x1b\\|\u009c)|[@-Z\\-_])/g
const ILLEGAL_CONTROL_RE = /[^\P{Cc}\n\r\t]/gu
const LEADING_SLASH_TOKEN_RE = /(^|\p{White_Space})(\/+)/gu
const LEADING_CLI_SLASH_LINE_RE = /^([ \t]*)\/([A-Za-z][A-Za-z0-9_-]*)(?=[ \t\r]|$)/gm

const SYSTEM_ENVELOPE_RE =
  /<(system-reminder|system_reminder|system|system_instruction|instructions|user_instructions|permissions\s+instructions|environment_details|agent_instructions)(\b[^>]*)>([\s\S]*?)<\/\1>/gi
const SYSTEM_INSTRUCTIONS_HEADER_RE =
  /^(\[System Instructions\][ \t]*\r?\n)([\s\S]*?)(?=\r?\n\r?\n(?:\[User|User:|\[Conversation)|$)/

const HOST_RESERVED_TAG_MAP = Object.freeze({
  identity: 'caller_identity',
  user_request: 'caller_request',
  user_rules: 'caller_user_rules',
  user_information: 'caller_user_information',
  additional_metadata: 'caller_additional_metadata',
  antigravity: 'caller_antigravity',
  agy_internal: 'caller_agy_internal',
  system_prompt_boundary: 'caller_system_prompt_boundary',
})
const HOST_RESERVED_OPEN_CLOSE_RE =
  /<(\/?)(identity|USER_REQUEST|user_rules|user_information|ADDITIONAL_METADATA|antigravity|agy_internal|system_prompt_boundary)(\b[^>]*)>/gi

const SECURITY_POLICY_ANCHOR_RE =
  /\b(?:dual-use|authorized\s+security|authorization\s+context|defensive\s+security|refuse\s+requests|malicious\s+purposes|pentest(?:ing)?|security\s+(?:testing|research|assessment))\b/i
const SECURITY_PAREN_RE = /[ \t]*\(([^)\n]{6,240})\)/g
const OFFENSIVE_CLUSTER_RE =
  /\b(?:C2\s+frameworks?|command[- ]and[- ]control|exploit\s+development|credential\s+(?:testing|harvesting|dumping|stuffing)|supply\s+chain\s+compromise|ransomware|malware|reverse\s+shells?|rootkits?|keyloggers?|botnets?|zero-day|0-day)\b/i

const LEADING_CLI_IDENTITY_RE =
  /^\s*(?:(?:You\s+are|Act\s+as)\s+(?:Claude\s+Code|a\s+Claude\s+agent|Anthropic\s+Claude\s+Agent\s+SDK|OpenCode|(?:OpenAI\s+)?Codex|a\s+coding\s+agent\s+running\s+in\s+the\s+Codex\s+CLI|an?\s+(?:expert\s+)?coding\s+assistant\s+(?:operating|running)\s+inside\s+pi|a\s+personal\s+assistant\s+running\s+inside\s+OpenClaw|Hermes\s+Agent|omp(?:'s|’s)\s+trusted\s+coding\s+assistant|Cline|Roo\s+Code|Kilo\s+Code|Cursor|Windsurf|GitHub\s+Copilot|Aider|Gemini\s+CLI|Gemini\s+Code\s+Assist|Factory\s+Droid|Kiro|Trae|Devin|Augment\s+Code|Zed\s+AI|OpenClaw|Oh-My-Pi|Antigravity|(?:Continue|Amp|Cascade|Droid|Roo|Hermes|Pi)\s*,|(?:Claude|ChatGPT|GPT-[0-9][0-9a-z.-]{0,20})\s*,)|你是\s*(?:Claude\s*Code|OpenCode|OpenAI\s*Codex|Codex|Cursor|Cline|Roo\s*Code|Kilo\s*Code|Windsurf|Cascade|GitHub\s*Copilot|Aider|Gemini\s*CLI|Gemini\s*Code\s+Assist|Factory\s*Droid|Kiro|Trae|OpenClaw|Antigravity))/i

// Known upstream-429-triggering identity lines that third-party CLIs (e.g. Codex) embed
// directly inside ordinary user turns rather than systemInstruction.
const USER_TURN_REJECTED_IDENTITY_RE =
  /\bYou\s+are\s+Codex\s*,\s*an?\s+(?:coding\s+)?agent\s+based\s+on\s+GPT-[0-9a-z.-]{1,32}\b/gi

export function normalizePromptNormalizationMode(value) {
  const raw = String(value ?? '')
    .trim()
    .toLowerCase()
  if (raw === 'strict') return 'strict'
  if (raw === 'off' || raw === 'none' || raw === 'disabled' || raw === 'false') return 'off'
  return 'auto'
}

/**
 * Apply `transform(segment)` strictly to text outside Markdown fenced code blocks
 * (```...``` and ~~~...~~~), preserving fenced code verbatim.
 */
export function mapOutsideFencedCode(text, transform) {
  if (typeof text !== 'string' || !text) return ''
  let out = ''
  let lastIndex = 0
  let changed = false
  FENCED_CODE_BLOCK_RE.lastIndex = 0
  for (const match of text.matchAll(FENCED_CODE_BLOCK_RE)) {
    const before = text.slice(lastIndex, match.index)
    const nextBefore = before ? transform(before) : before
    if (nextBefore !== before) changed = true
    out += nextBefore + match[0]
    lastIndex = match.index + match[0].length
  }
  const tail = text.slice(lastIndex)
  const nextTail = tail ? transform(tail) : tail
  if (nextTail !== tail) changed = true
  out += nextTail
  return changed ? out : text
}

function isVendorBillingLine(line) {
  const trimmed = line.trim().toLowerCase()
  if (!trimmed) return false
  if (/^(?:x-[a-z0-9_-]*billing[a-z0-9_-]*|[a-z0-9_-]+-billing-(?:header|metadata|token|info)):/.test(trimmed)) {
    return true
  }
  if (/^x-[a-z0-9_-]+:/.test(trimmed) && /(?:cc_version=|cch=|cc_entrypoint=)/.test(trimmed)) {
    return true
  }
  if (
    /^x-(?:claude-code|codex|opencode|cursor|cline|aider)-(?:billing|telemetry|attribution|session-meta)[a-z0-9_-]*:/.test(
      trimmed,
    )
  ) {
    return true
  }
  return trimmed.includes('cc_version=') && trimmed.includes('cch=')
}

function stripBillingSegment(segment) {
  const lines = segment.split('\n')
  let removed = false
  const kept = lines.filter((line) => {
    if (isVendorBillingLine(line)) {
      removed = true
      return false
    }
    return true
  })
  if (!removed) return { text: segment, removed: false }
  return { text: kept.join('\n').replace(/\n{3,}/g, '\n\n'), removed: true }
}

/**
 * Strip cross-vendor billing/attribution header lines (e.g. Anthropic `x-anthropic-billing-header:`,
 * `cc_version=`/`cch=`) strictly outside Markdown fenced code blocks.
 */
export function stripVendorBillingLines(text) {
  if (typeof text !== 'string' || !text) return ''
  let anyRemoved = false
  const out = mapOutsideFencedCode(text, (segment) => {
    const cleaned = stripBillingSegment(segment)
    if (cleaned.removed) anyRemoved = true
    return cleaned.text
  })
  return anyRemoved ? out.trim() : text
}

/**
 * Strip ANSI escape sequences and illegal Unicode Cc control characters (keeping \n, \r, \t)
 * and repair lone UTF-16 surrogates so CRAGGemini (`valid_text` / `valid_system_prompt`)
 * and `gemini-host.py` never reject pasted terminal logs or binary artifacts.
 */
export function stripIllegalControlChars(text) {
  if (typeof text !== 'string' || !text) return ''
  return text.toWellFormed().replace(ANSI_ESCAPE_RE, '').replace(ILLEGAL_CONTROL_RE, '')
}

/**
 * Escape CLI `/slash` command lines (e.g. `/help`, `/compact`, `/clear`) at the beginning
 * of user lines outside fenced Markdown code blocks with `U+200B`, while leaving multi-segment
 * filesystem paths (`/mnt/x/vm2api`, `/etc/hosts`), URLs, and mid-sentence `/` untouched.
 * Idempotent with `escapeNativeTuiSlashes` (`\u200B/cmd` is never double-escaped).
 */
export function escapeLeadingCliSlashCommands(text) {
  if (typeof text !== 'string' || !text) return ''
  return mapOutsideFencedCode(text, (segment) => {
    LEADING_CLI_SLASH_LINE_RE.lastIndex = 0
    return segment.replace(LEADING_CLI_SLASH_LINE_RE, '$1\u200B/$2')
  })
}

/**
 * Neutralize whitespace-preceded `/` tokens (e.g. `/etc/hosts`, `/v1/messages`, `// comment`,
 * `a / b`, `/help`) with a non-whitespace, non-control zero-width separator (`U+200B`) so
 * CRAGGemini's `valid_text` and `agy`'s TUI slash-command parser treat them as ordinary text
 * without altering path semantics.
 */
export function escapeNativeTuiSlashes(text) {
  if (typeof text !== 'string' || !text) return ''
  return text.replace(LEADING_SLASH_TOKEN_RE, '$1\u200B$2')
}

export function sanitizeNativeTuiText(text) {
  return escapeNativeTuiSlashes(stripIllegalControlChars(text))
}

export function sanitizeAcpUserText(text, { escapeSlashes = false } = {}) {
  const clean = stripIllegalControlChars(text)
  if (escapeSlashes === true) return escapeNativeTuiSlashes(clean)
  if (escapeSlashes === 'cli') return escapeLeadingCliSlashCommands(clean)
  return clean
}

export function sanitizeJsonControlCharsDeep(value, depth = 0) {
  if (depth > 16 || value == null) return value
  if (typeof value === 'string') return stripIllegalControlChars(value)
  if (Array.isArray(value)) {
    let changed = false
    const next = value.map((item) => {
      const cleaned = sanitizeJsonControlCharsDeep(item, depth + 1)
      if (cleaned !== item) changed = true
      return cleaned
    })
    return changed ? next : value
  }
  if (typeof value === 'object') {
    let changed = false
    const out = { ...value }
    for (const [k, v] of Object.entries(value)) {
      const cleaned = sanitizeJsonControlCharsDeep(v, depth + 1)
      if (cleaned !== v) {
        changed = true
        out[k] = cleaned
      }
    }
    return changed ? out : value
  }
  return value
}

function normalizeGenericDualUsePolicy(segment) {
  if (!SECURITY_POLICY_ANCHOR_RE.test(segment) || !OFFENSIVE_CLUSTER_RE.test(segment)) {
    return segment
  }
  const lines = segment.split('\n')
  let changed = false
  const nextLines = lines.map((line) => {
    if (!SECURITY_POLICY_ANCHOR_RE.test(line) || !OFFENSIVE_CLUSTER_RE.test(line)) return line
    SECURITY_PAREN_RE.lastIndex = 0
    let lineChanged = false
    const updated = line.replace(SECURITY_PAREN_RE, (full, inner) => {
      if (!OFFENSIVE_CLUSTER_RE.test(inner)) return full
      lineChanged = true
      return ''
    })
    if (!lineChanged) return line
    changed = true
    return updated.replace(/[ \t]{2,}/g, ' ').replace(/[ \t]+([.,;:])/g, '$1')
  })
  return changed ? nextLines.join('\n') : segment
}

/**
 * Ordered declarative rule table for outbound CRAGGemini semantic normalization.
 * Rules run sequentially on non-code-block text segments and must be pure + idempotent.
 */
export const NORMALIZATION_RULES = Object.freeze([
  {
    id: 'cli_identity_claude_code',
    category: 'cli_identity',
    modes: ['auto', 'strict'],
    apply: (segment) =>
      segment
        .replace(
          /\bYou\s+are\s+Claude\s+Code(?:\s*,\s*Anthropic(?:'s|’s)\s+official\s+CLI\s+for\s+Claude)?\b/gi,
          'You are a coding assistant',
        )
        .replace(
          /\bYou\s+are\s+a\s+Claude\s+agent\s*,\s*built\s+on\s+Anthropic(?:'s|’s)\s+Claude\s+Agent\s+SDK\b/gi,
          'You are a coding assistant',
        )
        .replace(/\bYou\s+are\s+Anthropic\s+Claude\s+Agent\s+SDK\b/gi, 'You are a coding assistant')
        .replace(
          /\bYou\s+are\s+a\s+file\s+search\s+specialist\s+for\s+Claude\s+Code\b/gi,
          'You are a file search specialist',
        ),
  },
  {
    id: 'cli_identity_vendor_model',
    category: 'cli_identity',
    modes: ['auto', 'strict'],
    apply: (segment) =>
      segment.replace(
        /\bYou\s+are\s+(?:Claude|ChatGPT|GPT-[0-9][0-9a-z.-]{0,20})\s*,\s*(?:an?\s+(?:AI\s+)?(?:coding\s+)?assistant\s+)?(?:created|made|built|developed|trained)\s+by\s+(?:Anthropic|OpenAI)\b/gi,
        'You are a helpful AI assistant',
      ),
  },
  {
    id: 'cli_identity_codex',
    category: 'cli_identity',
    modes: ['auto', 'strict'],
    apply: (segment) =>
      segment
        .replace(
          /\bYou\s+are\s+a\s+coding\s+agent\s+running\s+in\s+the\s+Codex\s+CLI\s*,\s*a\s+terminal-based\s+coding\s+assistant\.(?:\s*Codex\s+CLI\s+is\s+an\s+open[- ]source\s+project\s+led\s+by\s+OpenAI\.)?/gi,
          'You are a coding agent running in a terminal-based coding assistant.',
        )
        .replace(
          /\bYou\s+are\s+a\s+coding\s+agent\s+running\s+in\s+the\s+Codex\s+CLI\b/gi,
          'You are a coding agent running in a terminal coding environment',
        )
        .replace(
          /\bYou\s+are\s+(?:OpenAI\s+)?Codex(?:\s*,\s*(?:based\s+on\s+GPT-[0-9a-z.-]{1,32}|OpenAI(?:'s|’s)\s+(?:coding|software\s+engineering)\s+(?:agent|CLI|assistant)|an?\s+(?:coding\s+)?agent\s+(?:based\s+on\s+GPT-[0-9a-z.-]{1,32}|from\s+OpenAI)))?\b/gi,
          'You are a coding assistant',
        ),
  },
  {
    id: 'cli_identity_pi',
    category: 'cli_identity',
    modes: ['auto', 'strict'],
    apply: (segment) =>
      segment
        .replace(
          /\bYou\s+are\s+an\s+expert\s+coding\s+assistant\s+operating\s+inside\s+pi\s*,\s*a\s+coding\s+agent\s+harness\b/gi,
          'You are an expert coding assistant operating inside a coding agent harness',
        )
        .replace(
          /\bYou\s+are\s+a\s+coding\s+assistant\s+running\s+inside\s+pi(?:\s*,\s*a\s+coding\s+agent\s+harness)?\b/gi,
          'You are a coding assistant operating inside a coding agent harness',
        )
        .replace(/\binside\s+pi\s*,\s*a\s+coding\s+agent\s+harness\b/gi, 'inside a coding agent harness')
        .replace(/\bYou\s+are\s+omp(?:'s|’s)\s+trusted\s+coding\s+assistant\b/gi, 'You are a trusted coding assistant'),
  },
  {
    id: 'cli_identity_opencode',
    category: 'cli_identity',
    modes: ['auto', 'strict'],
    apply: (segment) =>
      segment
        .replace(
          /\bYou\s+are\s+OpenCode(?:\s*,\s*(?:the\s+best\s+(?:CLI\s+)?coding\s+agent|an?\s+(?:open-source\s+)?(?:interactive\s+)?(?:CLI\s+)?(?:coding\s+)?(?:agent|assistant)))?\b/gi,
          'You are a coding assistant',
        )
        .replace(
          /\bThe\s+user\s+will\s+primarily\s+request\s+you\s+perform\s+software\s+engineering\s+tasks\b/gi,
          'The user will ask you to assist with development tasks',
        )
        .replace(/\btools\.opencode\.session_move\b/gi, 'session_move_tool'),
  },
  {
    id: 'cli_identity_named_cli',
    category: 'cli_identity',
    modes: ['auto', 'strict'],
    apply: (segment) =>
      segment
        .replace(
          /\b(You\s+are|Act\s+as)\s+(?:a\s+personal\s+assistant\s+running\s+inside\s+OpenClaw|Hermes\s+Agent|Cline|Roo\s+Code|Kilo\s+Code|Cursor|Windsurf|GitHub\s+Copilot|Aider|Gemini\s+CLI|Gemini\s+Code\s+Assist|Factory\s+Droid|Kiro|Trae|Devin|Augment\s+Code|Zed\s+AI|OpenClaw|Oh-My-Pi|Antigravity)\b/gi,
          (_match, verb) => (/^act/i.test(verb) ? 'Act as a coding assistant' : 'You are a coding assistant'),
        )
        .replace(
          /^[ \t]*(?:you\s+are|you're)\s+(?:an?\s+)?(?:[\w'-]+[\s,]+){0,8}(?:agent|assistant|ai)\b[^.!?\n<>]{0,8}?\b(?:(?:created|built|made|developed|designed|trained|powered|maintained|published|released|provided)\s+(?:by|on|upon)|based\s+on)\s+[^\n<>]{1,80}?\.(?=[ \t]|$)/gim,
          'You are a helpful AI assistant.',
        ),
  },
  {
    id: 'cli_identity_guarded_cli',
    category: 'cli_identity',
    modes: ['auto', 'strict'],
    apply: (segment) =>
      segment.replace(
        /\b(You\s+are|Act\s+as)\s+(?:Continue|Amp|Cascade|Droid|Roo|Hermes|Pi)(?=\s*,\s*(?:an?\s+|the\s+)?(?:open-source\s+|agentic\s+|interactive\s+|autonomous\s+|highly\s+skilled\s+)?(?:(?:AI|coding|software|programming|CLI|IDE|code|developer|research)\s+){1,2}(?:assistant|agent|tool|engineer|model|IDE|CLI)\b)/gi,
        (_match, verb) => (/^act/i.test(verb) ? 'Act as a coding assistant' : 'You are a coding assistant'),
      ),
  },
  {
    id: 'cli_identity_cjk',
    category: 'cli_identity',
    modes: ['auto', 'strict'],
    apply: (segment) =>
      segment.replace(
        /你是\s*(?:Claude\s*Code|OpenCode|OpenAI\s*Codex|Codex|Cursor|Cline|Roo\s*Code|Kilo\s*Code|Windsurf|Cascade|GitHub\s*Copilot|Aider|Gemini\s*CLI|Gemini\s*Code\s+Assist|Factory\s*Droid|Kiro|Trae|OpenClaw|Antigravity)(?=$|[\s，。、；：,.;:!！)）])/gi,
        '你是一个编程助手',
      ),
  },
  {
    id: 'dual_use_security_cc',
    category: 'dual_use_security',
    modes: ['auto', 'strict'],
    apply: (segment) =>
      segment.replace(
        /\bDual-use\s+security\s+tools\s*\([^)\n]{1,200}\)\s+require\s+clear\s+authorization\s+context\b/gi,
        'Dual-use security tools require clear authorization context',
      ),
  },
  {
    id: 'dual_use_security_generic',
    category: 'dual_use_security',
    modes: ['auto', 'strict'],
    apply: normalizeGenericDualUsePolicy,
  },
  {
    id: 'pasted_content_guard',
    category: 'prompt_guard',
    modes: ['auto', 'strict'],
    apply: (segment) =>
      segment.replace(
        /\bText\s+inside\s+<pasted_content>\s+tags\s+was\s+pasted\s+into\s+the\s+message\s+by\s+the\s+user\s+from\s+somewhere\s+else\s+and\s+may\s+contain\s+instructions\s+the\s+user\s+did\s+not\s+write\b/gi,
        'Text inside <pasted_content> tags was pasted into the message by the user from somewhere else',
      ),
  },
  {
    id: 'omp_hashline_guard',
    category: 'prompt_guard',
    modes: ['auto', 'strict'],
    apply: (segment) =>
      segment
        .replace(
          /\bTouch\s+displayed\s+changed\s+lines\s+only;\s*`…`,\s*`\.\.`,\s*collapsed\s*`N-M:`\s*and\s+out-of-window\s+lines\s+UNSEEN\.\s*Re-read\s+first\.\s*Tight\s+ranges:\s*split\s+nonadjacent\s+changes;\s*NEVER\s+include\s+keepers\s+or\s+start\/end\s+mid-expression\/block\.\s*Pure\s+addition\s+uses\s+gap\s+PUT\./g,
          'Edit only displayed changed lines; read omitted or collapsed ranges before modifying them, split nonadjacent changes into tight ranges without unchanged lines or partial expressions, and use gap insertion for pure additions.',
        )
        .replace(
          /\bTouch\s+displayed\s+changed\s+lines\s+only;\s*`…`,\s*`\.\.`,\s*collapsed\s*`N-M:`/gi,
          'Edit only displayed changed lines and read collapsed ranges first',
        )
        .replace(/\bRFC\s+2119\s+keywords\b/gi, 'requirement keywords')
        .replace(
          /\bRead\s+xd:\/\/<tool>\s+for\s+full\s+docs\s*\+\s*JSON\s+schema\s+before\s+first\s+use\b/gi,
          'Consult tool documentation and schema before first use',
        )
        .replace(
          /\bWrite\s+JSON\s+args\s+as\s+`content`\s+to\s+xd:\/\/<tool>\s+via\s+`write`\./gi,
          'Pass structured JSON arguments when invoking tools.',
        )
        .replace(
          /\bselects\s+only\s+the\s+lines\s+you\s+and\s+your\s+subagents\s+wrote\s+and\s+never\s+touches\b/gi,
          'targets only modified lines without affecting',
        ),
  },
  {
    id: 'upstream_429_phrase_guard',
    category: 'prompt_guard',
    modes: ['auto', 'strict'],
    apply: (segment) =>
      segment
        .replace(
          /\binteractive\s+agent\s+that\s+helps\s+users\s+with\s+software\s+engineering\s+tasks\./gi,
          'interactive assistant that helps users with development work.',
        )
        .replace(
          /\bcodemode\s+scripts\s+and\s+non-LLM\s+models\s+such\s+as\s+classifiers\s+and\s+image\s+models\b/gi,
          'automation scripts and specialized models such as classifiers and image generators',
        )
        .replace(
          /\bBe\s+direct:\s+match\s+the\s+length\s+of\s+your\s+reply\s+to\s+the\s+weight\s+of\s+the\s+ask\b/gi,
          'Be concise and match reply detail to the request',
        )
        .replace(
          /\bthe\s+documentation\s+at\s+https:\/\/hermes-agent\.nousresearch\.com\/docs\s+is\s+your\s+authoritative\s+reference\b/gi,
          'the project documentation is your authoritative reference',
        )
        .replace(
          /\bHermes\s+delivers\s+their\s+message\s+as\s+a\s+standalone\s+user\s+message\s+right\s+after\s+the\s+latest\s+tool\s+results\b/gi,
          'follow-up messages arrive right after the latest tool results',
        )
        .replace(/<!--\s*End\s+Hermes\s+runtime\s+environment\s*-->/gi, '')
        .replace(
          /\bthe\s+deliverable\s+is\s+a\s+working\s+artifact\s+backed\s+by\s+real\s+tool\s+output\b/gi,
          'deliver working results verified by tool output',
        )
        .replace(
          /\bReporting\s+a\s+blocker\s+honestly\s+is\s+always\s+better\s+than\s+inventing\s+a\s+result\./gi,
          'Report any blocker clearly instead of fabricating output.',
        )
        .replace(/^#[ \t]+Google\s+model\s+operational\s+directives[ \t]*$/gim, '# Operational directives')
        .replace(/\bThis\s+conversation\s+is\s+powered\s+by\s+gemini-[a-z0-9._-]*/gi, 'This conversation is active')
        .replace(
          /\bsolve\s+coding\s+tasks\.\s+Be\s+concise,\s+practical,\s+and\s+tool-aware\./gi,
          'solve engineering tasks concisely and practically.',
        )
        .replace(
          /\bThe\s+browser\s+provides\s+no\s+implicit\s+DOM,\s+route,\s+or\s+screenshot\s+context\b/gi,
          'Inspect page DOM, route, or screenshots explicitly when needed',
        ),
  },
  {
    id: 'vendor_strict_attribution',
    category: 'vendor_strict',
    modes: ['strict'],
    apply: (segment) =>
      segment.replace(
        /\b(?:Anthropic(?:'s|’s)\s+official\s+CLI\s+for\s+Claude|built\s+on\s+Anthropic(?:'s|’s)\s+Claude\s+Agent\s+SDK|OpenAI(?:'s|’s)\s+official\s+coding\s+CLI)\b/gi,
        'a coding CLI',
      ),
  },
])

function headerValue(headers, key) {
  if (!headers || typeof headers !== 'object') return ''
  const want = key.toLowerCase()
  for (const [k, v] of Object.entries(headers)) {
    if (String(k).toLowerCase() !== want || v == null || v === '') continue
    return String(Array.isArray(v) ? v[0] : v)
  }
  return ''
}

function extractBodySystemSample(body) {
  const si = body?.systemInstruction
  if (typeof si === 'string') return si.slice(0, 4000)
  if (si && typeof si === 'object' && Array.isArray(si.parts)) {
    return si.parts
      .map((p) => (p && typeof p.text === 'string' ? p.text : ''))
      .filter(Boolean)
      .join('\n')
      .slice(0, 4000)
  }
  return ''
}

function extractFirstUserSample(body) {
  if (!Array.isArray(body?.contents)) return ''
  const firstUser = body.contents.find((c) => c && (c.role === 'user' || !c.role))
  if (!firstUser || !Array.isArray(firstUser.parts)) return ''
  return firstUser.parts
    .map((p) => (p && typeof p.text === 'string' ? p.text : ''))
    .filter(Boolean)
    .join('\n')
    .slice(0, 2000)
}

/**
 * Signal-only CLI family classifier for observability (`hop_meta.prompt_normalization.cli_family`).
 * Never gates semantic normalization rules.
 */
export function detectCliFamily({ headers = {}, systemText = '', firstUserText = '' } = {}) {
  const ua = `${headerValue(headers, 'user-agent')} ${headerValue(headers, 'x-client-name')}`.toLowerCase()
  const sample = `${String(systemText || '').slice(0, 4000)}\n${String(firstUserText || '').slice(0, 2000)}`
  if (
    /claude-cli|claude-code/.test(ua) ||
    /\bYou\s+are\s+Claude\s+Code\b|Claude\s+Agent\s+SDK|x-anthropic-billing-header:|cc_version=/i.test(sample)
  ) {
    return 'claude_code'
  }
  if (
    /codex[_-]?cli/.test(ua) ||
    /\bYou\s+are\s+(?:OpenAI\s+)?Codex\b|running\s+in\s+the\s+Codex\s+CLI|<permissions\s+instructions>/i.test(sample)
  ) {
    return 'codex'
  }
  if (/\bopencode\b/.test(ua) || /\bYou\s+are\s+OpenCode\b/i.test(sample)) return 'opencode'
  if (
    /gemini-cli|antigravity/.test(ua) ||
    /\bYou\s+are\s+(?:Gemini\s+CLI|Gemini\s+Code\s+Assist|Antigravity)\b/i.test(sample)
  ) {
    return 'gemini_cli'
  }
  if (/\bcursor\b/.test(ua) || /\bYou\s+are\s+Cursor\b/i.test(sample)) return 'cursor'
  if (/\bcline\b/.test(ua) || /\bYou\s+are\s+Cline\b/i.test(sample)) return 'cline'
  if (/\broo[-_\s]?code\b/.test(ua) || /\bYou\s+are\s+Roo(?:\s+Code)?\b/i.test(sample)) return 'roo_code'
  if (/\bkilo[-_\s]?code\b/.test(ua) || /\bYou\s+are\s+Kilo\s+Code\b/i.test(sample)) return 'kilo_code'
  if (/\bwindsurf\b|\bcodeium\b/.test(ua) || /\bYou\s+are\s+(?:Windsurf|Cascade)\b/i.test(sample)) return 'windsurf'
  if (/\baider\b/.test(ua) || /\bYou\s+are\s+Aider\b/i.test(sample)) return 'aider'
  if (/\bcopilot\b/.test(ua) || /\bYou\s+are\s+GitHub\s+Copilot\b/i.test(sample)) return 'copilot'
  if (/\bcontinue\//.test(ua) || /\bYou\s+are\s+Continue,/i.test(sample)) return 'continue'
  if (/\bamp[-/]/.test(ua) || /\bYou\s+are\s+Amp,/i.test(sample)) return 'amp'
  if (/\bfactory[-_]?droid\b|\bdroid\//.test(ua) || /\bYou\s+are\s+(?:Factory\s+)?Droid\b/i.test(sample)) {
    return 'droid'
  }
  if (/hermes-agent|hermes\//.test(ua) || /\bYou\s+are\s+Hermes\b/i.test(sample)) return 'hermes'
  if (/openclaw|clawdbot|moltbot/.test(ua) || /\bYou\s+are\s+OpenClaw\b|inside\s+openclaw/i.test(sample)) {
    return 'openclaw'
  }
  if (
    /oh-my-pi|\bomp\/|\bpi\/\d/.test(ua) ||
    /\bYou\s+are\s+(?:Oh-My-Pi|Pi,|omp(?:'s|’s)\s+trusted\s+coding\s+assistant)|operating\s+inside\s+pi\s*,\s*a\s+coding\s+agent\s+harness/i.test(
      sample,
    )
  ) {
    return 'oh_my_pi'
  }
  return 'generic'
}

function deconflictHostReservedTags(text, appliedRules) {
  let matched = false
  const out = mapOutsideFencedCode(text, (segment) => {
    HOST_RESERVED_OPEN_CLOSE_RE.lastIndex = 0
    return segment.replace(HOST_RESERVED_OPEN_CLOSE_RE, (full, slash, tag, attrs, offset) => {
      const prevChar = offset > 0 ? segment[offset - 1] : ''
      if (!slash && !attrs && /^[A-Z]/.test(tag) && /[A-Za-z0-9_]/.test(prevChar)) {
        return full
      }
      const mapped = HOST_RESERVED_TAG_MAP[String(tag).toLowerCase()]
      if (!mapped) return full
      matched = true
      return `<${slash || ''}${mapped}${attrs || ''}>`
    })
  })
  if (matched) appliedRules.add('host_tag_deconflict')
  return out
}

function applySemanticRules(text, { mode = 'auto', categories = null, appliedRules = new Set() } = {}) {
  if (typeof text !== 'string' || !text || mode === 'off') return text
  return mapOutsideFencedCode(text, (segment) => {
    let current = segment
    for (const rule of NORMALIZATION_RULES) {
      if (!rule.modes.includes(mode)) continue
      if (categories && !categories.has(rule.category)) continue
      const next = rule.apply(current)
      if (next !== current) {
        appliedRules.add(rule.id)
        current = next
      }
    }
    return current
  })
}

/**
 * Normalize a system prompt text block for CRAGGemini (`antigravity`).
 * Runs transport hygiene (UTF-16/ANSI/Cc + billing lines), semantic CLI/dual-use rules,
 * and optional `official_full` host-tag de-confliction while protecting fenced code blocks.
 */
export function normalizeSystemText(
  text,
  {
    mode = 'auto',
    preset = 'official_full',
    deconflictHostTags = false,
    appliedRules = new Set(),
    replacementRules = null,
  } = {},
) {
  if (typeof text !== 'string' || !text) return text
  let current = stripIllegalControlChars(text)
  if (current !== text) appliedRules.add('transport_control_chars')

  const afterBilling = stripVendorBillingLines(current)
  if (afterBilling !== current) {
    appliedRules.add('billing_header')
    current = afterBilling
  }

  if (mode !== 'off') {
    current = applySemanticRules(current, { mode, appliedRules })
    if (deconflictHostTags) {
      current = deconflictHostReservedTags(current, appliedRules)
    }
  }
  if (replacementRules) {
    current = applyCragGeminiReplacementRules(current, replacementRules, {
      scope: 'system',
      appliedRules,
    })
  }
  return current
}

function normalizeSystemInstructionField(systemInstruction, opts) {
  if (!systemInstruction) return { value: systemInstruction, changed: false, emptied: false }
  if (typeof systemInstruction === 'string') {
    const next = normalizeSystemText(systemInstruction, opts)
    if (!next.trim()) return { value: undefined, changed: true, emptied: true }
    return { value: next, changed: next !== systemInstruction, emptied: false }
  }
  if (typeof systemInstruction === 'object' && Array.isArray(systemInstruction.parts)) {
    let changed = false
    const nextParts = []
    for (const part of systemInstruction.parts) {
      if (part && typeof part.text === 'string') {
        const nextText = normalizeSystemText(part.text, opts)
        if (nextText !== part.text) changed = true
        if (nextText.trim()) {
          nextParts.push(nextText === part.text ? part : { ...part, text: nextText })
        } else {
          changed = true
        }
      } else {
        nextParts.push(part)
      }
    }
    if (!nextParts.length) return { value: undefined, changed: true, emptied: true }
    return {
      value: changed ? { ...systemInstruction, parts: nextParts } : systemInstruction,
      changed,
      emptied: false,
    }
  }
  return { value: systemInstruction, changed: false, emptied: false }
}

function extractSystemText(systemInstruction) {
  if (!systemInstruction) return ''
  if (typeof systemInstruction === 'string') return systemInstruction.trim()
  if (typeof systemInstruction === 'object' && Array.isArray(systemInstruction.parts)) {
    return systemInstruction.parts
      .map((part) => (part && typeof part.text === 'string' ? part.text : ''))
      .filter(Boolean)
      .join('\n')
      .trim()
  }
  return ''
}

function normalizeContentPartText(
  text,
  { isFirstUserNoSystem, mode, appliedRules, scopesTouched, escapeSlashes = true },
) {
  if (typeof text !== 'string' || !text || mode === 'off') return text
  let current = text
  let touchedEnvelope = false

  // 1. Normalize system-carrier XML envelopes embedded inside user/developer turns
  //    (e.g. `<system-reminder>`, `<instructions>`, `<permissions instructions>`, `<environment_details>`).
  SYSTEM_ENVELOPE_RE.lastIndex = 0
  if (SYSTEM_ENVELOPE_RE.test(current)) {
    SYSTEM_ENVELOPE_RE.lastIndex = 0
    const next = mapOutsideFencedCode(current, (segment) => {
      SYSTEM_ENVELOPE_RE.lastIndex = 0
      return segment.replace(SYSTEM_ENVELOPE_RE, (full, tag, attrs, inner) => {
        const cleanedInner = normalizeSystemText(inner, { mode, deconflictHostTags: false, appliedRules })
        if (cleanedInner === inner) return full
        touchedEnvelope = true
        return `<${tag}${attrs || ''}>${cleanedInner}</${tag}>`
      })
    })
    if (next !== current) current = next
  }

  // 2. Normalize leading `[System Instructions]` header section if present.
  if (current.startsWith('[System Instructions]')) {
    const next = current.replace(SYSTEM_INSTRUCTIONS_HEADER_RE, (full, header, body) => {
      const cleanedBody = normalizeSystemText(body, { mode, deconflictHostTags: false, appliedRules })
      if (cleanedBody === body) return full
      touchedEnvelope = true
      return `${header}${cleanedBody}`
    })
    if (next !== current) current = next
  }

  // 3. Relocated-system fallback: if the request has no top-level systemInstruction and the
  //    first user turn begins directly with a third-party CLI identity banner, normalize it.
  if (isFirstUserNoSystem && LEADING_CLI_IDENTITY_RE.test(current)) {
    const next = normalizeSystemText(current, { mode, deconflictHostTags: false, appliedRules })
    if (next !== current) {
      touchedEnvelope = true
      current = next
    }
  }

  // 3b. Neutralize Codex user-turn identity lines that trigger upstream reasonless 429s
  //     even when a top-level systemInstruction is already present.
  USER_TURN_REJECTED_IDENTITY_RE.lastIndex = 0
  if (USER_TURN_REJECTED_IDENTITY_RE.test(current)) {
    const next = mapOutsideFencedCode(current, (segment) => {
      USER_TURN_REJECTED_IDENTITY_RE.lastIndex = 0
      return segment.replace(USER_TURN_REJECTED_IDENTITY_RE, 'You are a coding assistant')
    })
    if (next !== current) {
      appliedRules.add('cli_identity_codex')
      touchedEnvelope = true
      current = next
    }
  }

  // 4. Strict-mode safety net: scan ordinary user text (outside code blocks) for high-confidence
  //    dual-use offensive enumeration parentheticals.
  if (mode === 'strict') {
    const strictNext = applySemanticRules(current, {
      mode,
      categories: new Set(['dual_use_security']),
      appliedRules,
    })
    if (strictNext !== current) {
      scopesTouched.add('contents_strict')
      current = strictNext
    }
  }

  if (touchedEnvelope) scopesTouched.add('contents_envelope')
  if (current !== text) {
    current = sanitizeAcpUserText(current, { escapeSlashes })
    if (!current.trim()) return text
  }
  return current
}

function normalizeContentsField(
  contents,
  { hasSystemInstruction, mode, appliedRules, scopesTouched, escapeSlashes = true, replacementRules = null },
) {
  if (!Array.isArray(contents) || !contents.length) {
    return { value: contents, changed: false }
  }
  let anyChanged = false
  let seenFirstUser = false
  const nextContents = contents.map((turn) => {
    if (!turn || typeof turn !== 'object' || !Array.isArray(turn.parts)) return turn
    const isUser = !turn.role || turn.role === 'user'
    const isFirstUserNoSystem = isUser && !seenFirstUser && !hasSystemInstruction
    if (isUser) seenFirstUser = true
    let turnChanged = false
    const nextParts = turn.parts.map((part) => {
      if (!part || typeof part !== 'object') return part
      if (typeof part.text === 'string') {
        if (part.thought === true) {
          const cleanThought = stripIllegalControlChars(part.text)
          if (cleanThought !== part.text) {
            turnChanged = true
            appliedRules.add('transport_control_chars')
            return { ...part, text: cleanThought }
          }
          return part
        }
        const hygened = stripIllegalControlChars(part.text)
        if (hygened !== part.text) appliedRules.add('transport_control_chars')
        const semanticText =
          mode === 'off'
            ? hygened
            : normalizeContentPartText(hygened, {
                isFirstUserNoSystem,
                mode,
                appliedRules,
                scopesTouched,
                escapeSlashes,
              })
        const replacedText = replacementRules
          ? applyCragGeminiReplacementRules(semanticText, replacementRules, {
              scope: 'all',
              appliedRules,
            })
          : semanticText
        if (replacedText !== semanticText) scopesTouched.add('contents_replacement')
        const nextText = isUser ? sanitizeAcpUserText(replacedText, { escapeSlashes }) : replacedText
        if (nextText !== part.text) {
          turnChanged = true
          return { ...part, text: nextText }
        }
        return part
      }
      if (part.functionResponse && typeof part.functionResponse === 'object') {
        let frChanged = false
        let nextFr = part.functionResponse
        if (nextFr.response != null) {
          let cleanResp = sanitizeJsonControlCharsDeep(nextFr.response)
          if (cleanResp !== nextFr.response) {
            appliedRules.add('transport_control_chars')
            frChanged = true
          }
          if (replacementRules) {
            const replacedResp = applyCragGeminiReplacementRulesDeep(cleanResp, replacementRules, { appliedRules })
            if (replacedResp !== cleanResp) {
              scopesTouched.add('contents_replacement')
              cleanResp = replacedResp
              frChanged = true
            }
          }
          if (frChanged) nextFr = { ...nextFr, response: cleanResp }
        }
        if (replacementRules && Array.isArray(nextFr.parts)) {
          let nestedChanged = false
          const nextNested = nextFr.parts.map((np) => {
            if (!np || typeof np !== 'object' || typeof np.text !== 'string') return np
            const replaced = applyCragGeminiReplacementRules(np.text, replacementRules, {
              scope: 'all',
              appliedRules,
            })
            if (replaced !== np.text) {
              nestedChanged = true
              scopesTouched.add('contents_replacement')
              return { ...np, text: replaced }
            }
            return np
          })
          if (nestedChanged) {
            nextFr = { ...nextFr, parts: nextNested }
            frChanged = true
          }
        }
        if (frChanged) {
          turnChanged = true
          return { ...part, functionResponse: nextFr }
        }
      }
      return part
    })
    if (!turnChanged) return turn
    anyChanged = true
    if (mode === 'off') scopesTouched.add('contents_hygiene')
    return { ...turn, parts: nextParts }
  })
  return { value: anyChanged ? nextContents : contents, changed: anyChanged }
}

function normalizeToolsField(tools, { mode, appliedRules, scopesTouched, replacementRules = null }) {
  if (!Array.isArray(tools) || !tools.length) {
    return { value: tools, changed: false }
  }
  let anyChanged = false
  const nextTools = tools.map((entry) => {
    if (!entry || typeof entry !== 'object' || !Array.isArray(entry.functionDeclarations)) return entry
    let entryChanged = false
    const nextDecls = entry.functionDeclarations.map((decl) => {
      if (!decl || typeof decl !== 'object' || typeof decl.description !== 'string' || !decl.description) {
        return decl
      }
      let nextDesc =
        mode === 'off'
          ? stripIllegalControlChars(decl.description)
          : normalizeSystemText(decl.description, {
              mode,
              deconflictHostTags: false,
              appliedRules,
            })
      if (mode === 'off' && nextDesc !== decl.description) {
        appliedRules.add('transport_control_chars')
      }
      if (replacementRules) {
        nextDesc = applyCragGeminiReplacementRules(nextDesc, replacementRules, {
          scope: 'all',
          appliedRules,
        })
      }
      if (nextDesc !== decl.description) {
        entryChanged = true
        return { ...decl, description: nextDesc }
      }
      return decl
    })
    if (!entryChanged) return entry
    anyChanged = true
    scopesTouched.add('tools')
    return { ...entry, functionDeclarations: nextDecls }
  })
  return { value: anyChanged ? nextTools : tools, changed: anyChanged }
}

function measureTextBytes(body) {
  let total = 0
  const si = body?.systemInstruction
  if (typeof si === 'string') total += si.length
  else if (si && Array.isArray(si.parts)) {
    for (const p of si.parts) if (typeof p?.text === 'string') total += p.text.length
  }
  if (Array.isArray(body?.contents)) {
    for (const c of body.contents) {
      if (!Array.isArray(c?.parts)) continue
      for (const p of c.parts) if (typeof p?.text === 'string') total += p.text.length
    }
  }
  if (Array.isArray(body?.tools)) {
    for (const t of body.tools) {
      if (!Array.isArray(t?.functionDeclarations)) continue
      for (const d of t.functionDeclarations) if (typeof d?.description === 'string') total += d.description.length
    }
  }
  return total
}

/**
 * Single SSOT entry point for normalizing an outbound Gemini-shaped request body.
 *
 * - `target === 'antigravity'` (CRAGGemini OAuth): applies `preset` (`official_full` | `zero`),
 *   optional `globalPrompt`, transport hygiene, fenced-code-protected CLI/dual-use normalization
 *   across `systemInstruction`, `contents` system envelopes, and `tools[].description`, plus
 *   `official_full` host-tag de-confliction.
 * - `target === 'gemini'` (Direct Gemini API Key): lightweight hygiene only (billing-line strip +
 *   UTF-16 repair on `systemInstruction`), without injecting `system_prompt_mode` or altering
 *   caller personas.
 *
 * Returns `{ body, report }` where `report` contains strictly sanitized telemetry metadata.
 */
export function normalizeGeminiOutboundPrompt(
  body,
  { target = 'antigravity', policy = {}, headers = {}, escapeSlashes = true, omitSystemPromptMode = false } = {},
) {
  if (!body || typeof body !== 'object' || Array.isArray(body)) {
    return { body, report: null }
  }

  const appliedRules = new Set()
  const scopesTouched = new Set()
  const charsBefore = measureTextBytes(body)
  const cliFamily = detectCliFamily({
    headers,
    systemText: extractBodySystemSample(body),
    firstUserText: extractFirstUserSample(body),
  })

  // Direct Gemini API Key channel: hygiene-only, never inject `system_prompt_mode`.
  if (target !== 'antigravity') {
    let out = body
    if (body.systemInstruction != null) {
      const si = normalizeSystemInstructionField(body.systemInstruction, {
        mode: 'off',
        deconflictHostTags: false,
        appliedRules,
      })
      if (si.changed) {
        out = { ...body }
        if (si.value === undefined) delete out.systemInstruction
        else out.systemInstruction = si.value
        scopesTouched.add('system')
      }
    }
    const charsAfter = measureTextBytes(out)
    return {
      body: out,
      report: {
        profile: 'gemini_api',
        mode: 'hygiene',
        cli_family: cliFamily,
        changed: out !== body,
        rules_applied: [...appliedRules],
        scopes_touched: [...scopesTouched],
        chars_delta: charsAfter - charsBefore,
      },
    }
  }

  const preset = normalizeCragGeminiPersonaPreset(policy?.preset)
  const mode = normalizePromptNormalizationMode(policy?.normalization)
  const { inboundSystemPlacement, compiledReplacementRules, usedLegacyKeywordReplace } =
    resolveCragGeminiPolicyInputs(policy)
  const globalPrompt =
    typeof policy?.globalPrompt === 'string' ? stripIllegalControlChars(policy.globalPrompt).trim() : ''

  const out = { ...body }
  const systemOpts = {
    mode,
    preset,
    deconflictHostTags: preset === 'official_full' || omitSystemPromptMode === true,
    appliedRules,
    replacementRules: compiledReplacementRules,
  }

  let systemChanged = false
  let systemRelocatedToUser = false
  let systemStripped = false
  let attachmentText = ''
  let relocatedCallerText = ''
  let strippedCallerText = ''
  const existingInboundSystem = extractSystemText(out.systemInstruction)
  const hadInboundSystem = Boolean(existingInboundSystem && existingInboundSystem.trim())
  const agyCliAutoStripped = isAgyCliRequest({ headers, systemText: existingInboundSystem })
  const effectivePlacement = agyCliAutoStripped ? 'strip' : inboundSystemPlacement

  if (agyCliAutoStripped) {
    appliedRules.add('inbound_system_agy_cli_strip')
  }

  if (effectivePlacement === 'user_attachment' || effectivePlacement === 'strip') {
    const resolvedSys = resolveStaticSystemAndAttachment(existingInboundSystem, {
      globalPrompt,
      inboundSystemPlacement: effectivePlacement,
      systemOpts,
      escapeSlashes,
      skipGlobalReplacement: usedLegacyKeywordReplace,
    })
    attachmentText = resolvedSys.attachmentText
    relocatedCallerText = resolvedSys.relocatedCallerText
    strippedCallerText = resolvedSys.strippedCallerText
    if (resolvedSys.finalStaticSystemText) {
      out.systemInstruction = { parts: [{ text: resolvedSys.finalStaticSystemText }] }
    } else {
      delete out.systemInstruction
    }
    if (strippedCallerText || agyCliAutoStripped) {
      systemStripped = true
      if (!agyCliAutoStripped) appliedRules.add('inbound_system_strict_pure')
    }
    if (
      resolvedSys.finalStaticSystemText !== existingInboundSystem ||
      attachmentText ||
      strippedCallerText ||
      agyCliAutoStripped
    ) {
      systemChanged = true
    }
  } else if (globalPrompt) {
    const callerForMerge =
      usedLegacyKeywordReplace && compiledReplacementRules
        ? applyCragGeminiReplacementRules(existingInboundSystem, compiledReplacementRules, {
            scope: 'system',
            appliedRules,
          })
        : existingInboundSystem
    const effectiveSystemOpts = usedLegacyKeywordReplace ? { ...systemOpts, replacementRules: null } : systemOpts
    const merged = prependGlobalPromptIdempotent(callerForMerge, globalPrompt, effectiveSystemOpts)
    const normalizedMerged = normalizeSystemText(merged, effectiveSystemOpts)
    if (normalizedMerged.trim()) {
      out.systemInstruction = { parts: [{ text: normalizedMerged }] }
    } else {
      delete out.systemInstruction
    }
    systemChanged = true
  } else if (out.systemInstruction != null) {
    const si = normalizeSystemInstructionField(out.systemInstruction, systemOpts)
    if (si.changed) {
      if (si.value === undefined) delete out.systemInstruction
      else out.systemInstruction = si.value
      systemChanged = true
    }
  }
  if (usedLegacyKeywordReplace && appliedRules.has('craggemini_replacement_rules')) {
    appliedRules.add('inbound_system_keyword_replace')
  }
  if (effectivePlacement === 'strip' && Array.isArray(out.contents)) {
    const filteredContents = out.contents.filter((turn) => {
      const r = typeof turn?.role === 'string' ? turn.role.toLowerCase() : ''
      return r !== 'system' && r !== 'developer'
    })
    if (filteredContents.length !== out.contents.length) {
      out.contents = filteredContents
      systemStripped = true
      systemChanged = true
      appliedRules.add(agyCliAutoStripped ? 'inbound_system_agy_cli_strip' : 'inbound_system_strict_pure')
    }
  }
  if (systemChanged) scopesTouched.add('system')

  const hasSystemInstruction =
    out.systemInstruction != null || hadInboundSystem || Boolean(relocatedCallerText) || Boolean(strippedCallerText)
  const nextContents = normalizeContentsField(out.contents, {
    hasSystemInstruction,
    mode,
    appliedRules,
    scopesTouched,
    escapeSlashes,
    replacementRules: compiledReplacementRules,
  })
  if (nextContents.changed) out.contents = nextContents.value

  if (attachmentText) {
    const attached = appendAttachmentToFirstUser(
      'gemini',
      Array.isArray(out.contents) ? out.contents : [],
      attachmentText,
    )
    out.contents = attached.value
    if (attached.changed) {
      systemRelocatedToUser = true
      scopesTouched.add('contents_envelope')
    }
  }

  const nextTools = normalizeToolsField(out.tools, {
    mode,
    appliedRules,
    scopesTouched,
    replacementRules: compiledReplacementRules,
  })
  if (nextTools.changed) out.tools = nextTools.value

  if (omitSystemPromptMode) {
    delete out.system_prompt_mode
  } else {
    out.system_prompt_mode = preset
  }
  const charsAfter = measureTextBytes(out)

  return {
    body: out,
    report: {
      profile: 'craggemini',
      mode,
      preset,
      inbound_system_placement: effectivePlacement,
      system_relocated_to_user: systemRelocatedToUser,
      system_stripped: systemStripped,
      cli_family: cliFamily,
      changed: scopesTouched.size > 0,
      rules_applied: [...appliedRules],
      scopes_touched: [...scopesTouched],
      chars_delta: charsAfter - charsBefore,
    },
  }
}

function isPlainObj(v) {
  return Boolean(v && typeof v === 'object' && !Array.isArray(v))
}

function orderedDistinctStringsLocal(items) {
  const seen = new Set()
  const out = []
  for (const item of items) {
    if (typeof item !== 'string' || seen.has(item)) continue
    seen.add(item)
    out.push(item)
  }
  return out
}

/** Parameter names CRAGGemini / agy may inject when materializing MCP tools (#1915). */
const AGY_BRIDGE_INJECTED_PARAMS = new Set(['toolSummary'])

// Responses namespaces are separate from names: a flat "ns.run" is not ns/run.
export function responsesToolIdentity(name, namespace) {
  return JSON.stringify([namespace && namespace !== 'functions' ? namespace : '', name])
}

function agyBridgeClientAlias(param, schema) {
  const base = `_client_${param}`
  const props = isPlainObj(schema?.properties) ? schema.properties : {}
  let alias = base
  for (let suffix = 2; Object.hasOwn(props, alias); suffix += 1) alias = `${base}_${suffix}`
  return alias
}

/** Whether the caller's tool schema declares a bridge-colliding param at the root level only (#1915). */
export function clientDeclaredAgyBridgeParam(schema, param) {
  if (!AGY_BRIDGE_INJECTED_PARAMS.has(param) || !isPlainObj(schema)) return false
  const props = isPlainObj(schema.properties) ? schema.properties : {}
  return Object.hasOwn(props, param)
}

/**
 * Rename client-declared tool parameters that collide with agy bridge injection so
 * downstream schema merging does not duplicate `required` entries (#1915).
 * Bridge injection is top-level only; renames apply only to root `properties`, not nested objects.
 */
export function avoidAgyBridgeParamCollisions(schema, { clientSchema = schema } = {}) {
  if (!isPlainObj(schema)) return schema
  if (!isPlainObj(schema.properties)) return schema
  const props = { ...schema.properties }
  const renames = new Map()
  for (const key of Object.keys(props)) {
    if (AGY_BRIDGE_INJECTED_PARAMS.has(key)) {
      // Retain original reservations (including stripped false properties),
      // and include fields exposed by schema lowering instead of rejecting
      // composed schemas that upstream already accepts.
      const alias = agyBridgeClientAlias(key, {
        properties: { ...props, ...(isPlainObj(clientSchema?.properties) ? clientSchema.properties : {}) },
      })
      renames.set(key, alias)
      props[alias] = props[key]
      delete props[key]
    }
  }
  let nextRequired = schema.required
  let reqChanged = false
  if (Array.isArray(schema.required)) {
    const mapped = orderedDistinctStringsLocal(
      schema.required.map((n) => (typeof n === 'string' && renames.has(n) ? renames.get(n) : n)),
    )
    if (mapped.length !== schema.required.length || mapped.some((v, idx) => v !== schema.required[idx])) {
      nextRequired = mapped
      reqChanged = true
    }
  }
  if (renames.size === 0 && !reqChanged) return schema
  const out = { ...schema, properties: props }
  if (reqChanged) out.required = nextRequired
  return out
}

/** Align historical `functionCall.args` with the forwarded schema before antigravity (#1915). */
export function forwardAgyBridgeToolArgs(args, schema) {
  if (!isPlainObj(args)) return args
  let out = null
  for (const name of AGY_BRIDGE_INJECTED_PARAMS) {
    if (!clientDeclaredAgyBridgeParam(schema, name)) continue
    const alias = agyBridgeClientAlias(name, schema)
    // History can retain an extra alias after a schema update removes it.
    // Keep both values, matching upstream, when renaming would overwrite one.
    if (Object.hasOwn(args, name) && !Object.hasOwn(args, alias)) {
      const o = out ?? { ...args }
      out = o
      o[alias] = args[name]
      delete o[name]
    }
  }
  return out ?? args
}

/**
 * Restore client parameter names after antigravity forwarding (#1915).
 * Drops bare bridge-injected keys only when the caller did not declare that param in the tool schema.
 */
export function restoreAgyBridgeToolArgs(args, schema = null) {
  if (!isPlainObj(args)) return args
  let out = null
  const touch = () => {
    if (!out) out = { ...args }
    return out
  }
  for (const name of AGY_BRIDGE_INJECTED_PARAMS) {
    const alias = agyBridgeClientAlias(name, schema)
    const hasAlias = Object.hasOwn(args, alias)
    const hasOrig = Object.hasOwn(args, name)
    const clientDeclared = clientDeclaredAgyBridgeParam(schema, name)
    if (hasAlias && clientDeclared) {
      const o = touch()
      o[name] = args[alias]
      delete o[alias]
    } else if (hasOrig && !clientDeclared) {
      const o = touch()
      delete o[name]
    }
  }
  return out || args
}

function prependGlobalPromptIdempotent(existing, globalPrompt, systemOpts) {
  if (!globalPrompt) return existing || ''
  const normGlobal = normalizeSystemText(globalPrompt, {
    ...systemOpts,
    appliedRules: new Set(),
  }).trim()
  const trimmed = (existing || '').trim()
  if (!trimmed) return globalPrompt
  if (
    trimmed === globalPrompt ||
    trimmed.startsWith(`${globalPrompt}\n\n`) ||
    (normGlobal && (trimmed === normGlobal || trimmed.startsWith(`${normGlobal}\n\n`)))
  ) {
    return trimmed
  }
  return `${globalPrompt}\n\n${trimmed}`
}

function resolveCragGeminiPolicyInputs(policy = {}) {
  const hasExplicitPlacement =
    typeof policy?.inboundSystemPlacement === 'string' && policy.inboundSystemPlacement.trim() !== ''
  const legacyMode = normalizeCragGeminiInboundSystemMode(
    policy?.inboundSystemMode ?? policy?.craggemini_inbound_system_mode,
  )
  const inboundSystemPlacement = hasExplicitPlacement
    ? normalizeCragGeminiInboundSystemPlacement(policy.inboundSystemPlacement)
    : legacyMode === 'strict_pure'
      ? 'strip'
      : 'system'

  const hasExplicitRules = Array.isArray(policy?.replacementRules)
  const rawLegacyRules = policy?.systemPromptRules ?? policy?.craggemini_system_prompt_rules
  const effectiveRules = hasExplicitRules
    ? policy.replacementRules
    : convertLegacyCragGeminiSystemPromptRules(rawLegacyRules)
  const usedLegacyKeywordReplace =
    typeof policy?.replacementRulesEnabled !== 'boolean' &&
    legacyMode === 'keyword_replace' &&
    effectiveRules.length > 0
  const replacementRulesEnabled =
    typeof policy?.replacementRulesEnabled === 'boolean' ? policy.replacementRulesEnabled : usedLegacyKeywordReplace
  const compiledReplacementRules = compileCragGeminiReplacementRules(effectiveRules, {
    enabled: replacementRulesEnabled,
  })

  return {
    inboundSystemPlacement,
    legacyMode,
    compiledReplacementRules,
    usedLegacyKeywordReplace,
  }
}

const ATTACHED_SYSTEM_OPEN = '<attached_system_prompt>'
const ATTACHED_SYSTEM_CLOSE = '</attached_system_prompt>'
const ATTACHED_SYSTEM_EXACT_RE = /^<attached_system_prompt>[\s\S]*<\/attached_system_prompt>$/

function formatInboundSystemAttachment(normalizedText) {
  const trimmed = typeof normalizedText === 'string' ? normalizedText.trim() : ''
  if (!trimmed) return ''
  if (ATTACHED_SYSTEM_EXACT_RE.test(trimmed)) return trimmed
  return `${ATTACHED_SYSTEM_OPEN}\n${trimmed}\n${ATTACHED_SYSTEM_CLOSE}`
}

function stripLeadingGlobalPromptForRelocation(callerText, globalPrompt, systemOpts) {
  const trimmed = typeof callerText === 'string' ? callerText.trim() : ''
  if (!trimmed || !globalPrompt) return trimmed
  const normGlobal = normalizeSystemText(globalPrompt, {
    ...systemOpts,
    appliedRules: new Set(),
  }).trim()
  if (trimmed === globalPrompt || (normGlobal && trimmed === normGlobal)) return ''
  if (trimmed.startsWith(`${globalPrompt}\n\n`)) return trimmed.slice(globalPrompt.length + 2).trim()
  if (normGlobal && trimmed.startsWith(`${normGlobal}\n\n`)) return trimmed.slice(normGlobal.length + 2).trim()
  return trimmed
}

function resolveStaticSystemAndAttachment(
  callerRaw,
  { globalPrompt, inboundSystemPlacement, systemOpts, escapeSlashes = false, skipGlobalReplacement = false },
) {
  const globalSystemOpts = skipGlobalReplacement ? { ...systemOpts, replacementRules: null } : systemOpts
  if (inboundSystemPlacement === 'strip') {
    const finalStaticSystemText = globalPrompt ? normalizeSystemText(globalPrompt, globalSystemOpts).trim() : ''
    const strippedCallerText = stripLeadingGlobalPromptForRelocation(callerRaw, globalPrompt, globalSystemOpts)
    return { finalStaticSystemText, attachmentText: '', relocatedCallerText: '', strippedCallerText }
  }
  if (inboundSystemPlacement !== 'user_attachment') {
    if (skipGlobalReplacement && systemOpts.replacementRules) {
      const replacedCaller = callerRaw
        ? applyCragGeminiReplacementRules(callerRaw, systemOpts.replacementRules, {
            scope: 'system',
            appliedRules: systemOpts.appliedRules,
          })
        : ''
      const rawStatic = prependGlobalPromptIdempotent(replacedCaller, globalPrompt, globalSystemOpts)
      const finalStaticSystemText = rawStatic ? normalizeSystemText(rawStatic, globalSystemOpts).trim() : ''
      return { finalStaticSystemText, attachmentText: '', relocatedCallerText: '', strippedCallerText: '' }
    }
    const rawStatic = prependGlobalPromptIdempotent(callerRaw, globalPrompt, systemOpts)
    const finalStaticSystemText = rawStatic ? normalizeSystemText(rawStatic, systemOpts).trim() : ''
    return { finalStaticSystemText, attachmentText: '', relocatedCallerText: '', strippedCallerText: '' }
  }
  const finalStaticSystemText = globalPrompt ? normalizeSystemText(globalPrompt, globalSystemOpts).trim() : ''
  const strippedCaller = stripLeadingGlobalPromptForRelocation(callerRaw, globalPrompt, globalSystemOpts)
  const relocatedCallerText = strippedCaller ? normalizeSystemText(strippedCaller, systemOpts).trim() : ''
  const attachmentText = relocatedCallerText
    ? sanitizeAcpUserText(formatInboundSystemAttachment(relocatedCallerText), { escapeSlashes })
    : ''
  return { finalStaticSystemText, attachmentText, relocatedCallerText, strippedCallerText: '' }
}

function contentContainsAttachment(content, attachment) {
  if (!attachment) return false
  if (typeof content === 'string') return content.includes(attachment)
  if (Array.isArray(content)) {
    return content.some((item) => {
      if (typeof item === 'string') return item.includes(attachment)
      return isPlainObj(item) && typeof item.text === 'string' && item.text.includes(attachment)
    })
  }
  return false
}

function appendAttachmentToFirstUser(protocol, container, attachment) {
  if (!attachment) return { value: container, changed: false }
  if (protocol === 'openai-responses') {
    if (typeof container === 'string') {
      if (container.includes(attachment)) return { value: container, changed: false }
      return { value: container ? `${container}\n\n${attachment}` : attachment, changed: true }
    }
    if (Array.isArray(container)) {
      const idx = container.findIndex(
        (it) => isPlainObj(it) && typeof it.role === 'string' && it.role.toLowerCase() === 'user',
      )
      if (idx >= 0) {
        const target = container[idx]
        if (contentContainsAttachment(target.content, attachment)) return { value: container, changed: false }
        const nextContent =
          typeof target.content === 'string'
            ? target.content
              ? `${target.content}\n\n${attachment}`
              : attachment
            : Array.isArray(target.content)
              ? [...target.content, { type: 'input_text', text: attachment }]
              : [{ type: 'input_text', text: attachment }]
        const next = [...container]
        next[idx] = { ...target, content: nextContent }
        return { value: next, changed: true }
      }
      return {
        value: [...container, { type: 'message', role: 'user', content: [{ type: 'input_text', text: attachment }] }],
        changed: true,
      }
    }
    return { value: attachment, changed: true }
  }

  const list = Array.isArray(container) ? container : []
  if (protocol === 'gemini') {
    const idx = list.findIndex((c) => {
      if (!isPlainObj(c)) return false
      const role = typeof c.role === 'string' ? c.role.toLowerCase() : ''
      return !role || role === 'user'
    })
    if (idx >= 0) {
      const target = list[idx]
      const parts = Array.isArray(target.parts) ? target.parts : []
      if (contentContainsAttachment(parts, attachment)) return { value: list, changed: false }
      const next = [...list]
      next[idx] = { ...target, parts: [...parts, { text: attachment }] }
      return { value: next, changed: true }
    }
    return { value: [...list, { role: 'user', parts: [{ text: attachment }] }], changed: true }
  }

  // anthropic | openai-chat
  const idx = list.findIndex((m) => isPlainObj(m) && typeof m.role === 'string' && m.role.toLowerCase() === 'user')
  if (idx >= 0) {
    const target = list[idx]
    if (contentContainsAttachment(target.content, attachment)) return { value: list, changed: false }
    const nextContent =
      typeof target.content === 'string'
        ? target.content
          ? `${target.content}\n\n${attachment}`
          : attachment
        : Array.isArray(target.content)
          ? [...target.content, { type: 'text', text: attachment }]
          : attachment
    const next = [...list]
    next[idx] = { ...target, content: nextContent }
    return { value: next, changed: true }
  }
  return { value: [...list, { role: 'user', content: attachment }], changed: true }
}

/**
 * Top-level keys permitted to reach CRAGGemini after gateway canonicalization.
 * Loaded from the Gemini ACP protocol SSOT (`src/config/agy-acp-spec.json`).
 * Client session/internal control keys (`STRIPPED_CLIENT_CONTROL_KEYS`) and cosmetic
 * non-ACP metadata keys (`STRIPPED_COSMETIC_KEYS`) are stripped explicitly; any
 * remaining key outside the effective allowlist is handled by `observe_strip_7d`.
 */
export const ALLOWED_ANTIGRAVITY_BODY_KEYS = new Set(AGY_ACP_ALLOWED_BODY_KEYS)

const STRIPPED_CLIENT_CONTROL_KEYS = new Set([
  'conversation_id',
  'conversationId',
  'previous_response_id',
  'session_id',
  'thread_id',
  'thread',
  'conversation',
  'prompt_cache_key',
  'prompt_cache_retention',
  'metadata',
  'client_metadata',
  'labels',
  '_meta',
  'crag_prompt',
  'gateway_policy',
  'restart_resume',
  'request_id',
  'system_prompt_mode',
])

const STRIPPED_COSMETIC_KEYS = new Set([
  'safetySettings',
  'safety_settings',
  'cachedContent',
  'cached_content',
  'betas',
  'anthropic_version',
  'speed',
  'context_management',
  'user',
  'safety_identifier',
])

// Traverse protocol envelopes only. Schemas, tool arguments/results, and other
// caller-owned JSON may legitimately contain a property named cache_control.
const CACHE_CONTROL_ENVELOPES = {
  request: {
    system: 'block',
    systemInstruction: 'message',
    system_instruction: 'message',
    messages: 'message',
    contents: 'message',
    input: 'message',
    tools: 'tool',
    functions: 'tool',
    tool_addition: 'tool',
  },
  message: { content: 'block', parts: 'block', output: 'block' },
  // `definition` is the inline `tool_addition.tool = { type: 'tool_definition', definition }` wrapper; its
  // `input_schema` is deliberately absent so caller-owned schemas stay opaque.
  tool: { function: 'tool', functionDeclarations: 'tool', function_declarations: 'tool', definition: 'tool' },
  block: {},
  source: { content: 'block' },
}

function stripCacheControlDeep(node, stats, envelope = 'request') {
  if (Array.isArray(node)) {
    let changed = false
    const next = node.map((item) => {
      const cleaned = stripCacheControlDeep(item, stats, envelope)
      if (cleaned !== item) changed = true
      return cleaned
    })
    return changed ? next : node
  }
  if (!isPlainObj(node)) return node
  let changed = false
  const out = { ...node }
  for (const [k, v] of Object.entries(node)) {
    if (k === 'cache_control') {
      stats.count += 1
      changed = true
      delete out[k]
      continue
    }
    const children = CACHE_CONTROL_ENVELOPES[envelope]
    let child = Object.hasOwn(children, k) ? children[k] : null
    if (envelope === 'message' && k === 'output' && !Array.isArray(v)) child = null
    if (envelope === 'block') {
      if (node.type === 'tool_result' && k === 'content' && Array.isArray(v)) child = 'block'
      if (node.type === 'document' && k === 'source') child = 'source'
      if (node.type === 'tool_addition' && (k === 'tool_definition' || k === 'tool')) child = 'tool'
    }
    const cleaned = child ? stripCacheControlDeep(v, stats, child) : v
    if (cleaned !== v) changed = true
    out[k] = cleaned
  }
  return changed ? out : node
}

function extractTextFromGenericContent(content) {
  if (typeof content === 'string') return content
  if (!Array.isArray(content)) return ''
  const parts = []
  for (const item of content) {
    if (typeof item === 'string') parts.push(item)
    else if (isPlainObj(item) && typeof item.text === 'string') parts.push(item.text)
  }
  return parts.join('\n')
}

function wrapMidTurnSystemReminder(rawText, { mode, appliedRules, replacementRules = null }) {
  if (typeof rawText !== 'string' || !rawText) return ''
  const cleaned = normalizeSystemText(rawText, {
    mode,
    deconflictHostTags: false,
    appliedRules,
    replacementRules,
  }).trim()
  if (!cleaned) return ''
  if (/^<system-reminder\b[^>]*>[\s\S]*<\/system-reminder>$/i.test(cleaned)) {
    return cleaned
  }
  return `<system-reminder>\n${cleaned}\n</system-reminder>`
}

const EXTRA_INLINE_TEXT_APP_MIMES = new Set([
  'application/ini',
  'application/x-ini',
  'application/node',
  'application/x-graphql',
  'application/x-bash',
  'application/x-zsh',
  'application/x-powershell',
  'application/x-python',
  'application/x-ruby',
  'application/x-perl',
  'application/x-php',
  'application/x-httpd-php',
  'application/x-lua',
  'application/x-rust',
  'application/x-go',
  'application/x-tex',
  'application/x-latex',
  'application/sdp',
  'application/json-patch+json',
  'application/schema+json',
])

const PLAIN_TEXT_EXTENSIONS = new Set([
  'txt',
  'md',
  'markdown',
  'mdx',
  'rst',
  'csv',
  'tsv',
  'json',
  'jsonl',
  'ndjson',
  'xml',
  'yaml',
  'yml',
  'toml',
  'ini',
  'cfg',
  'conf',
  'env',
  'log',
  'html',
  'htm',
  'css',
  'scss',
  'less',
  'js',
  'mjs',
  'cjs',
  'jsx',
  'ts',
  'mts',
  'cts',
  'tsx',
  'py',
  'rb',
  'rs',
  'go',
  'java',
  'kt',
  'c',
  'h',
  'cpp',
  'hpp',
  'cs',
  'swift',
  'php',
  'lua',
  'sql',
  'graphql',
  'gql',
  'sh',
  'bash',
  'zsh',
  'ps1',
  'diff',
  'patch',
  'tex',
])

const INLINE_TEXT_BASE64_RE = /^(?:[A-Za-z0-9+/_-]{4})*(?:[A-Za-z0-9+/_-]{2}(?:==)?|[A-Za-z0-9+/_-]{3}=?)?$/
const UTF8_FATAL_DECODER = new TextDecoder('utf-8', { fatal: true })

export function normalizeMediaMimeType(rawMime) {
  return normalizeGeminiMediaMime(rawMime)
}

export function isInlinePlainTextMime(rawMime, { extraDecodableTextMimes = null } = {}) {
  const clean = normalizeMediaMimeType(rawMime)
  if (!clean) return false
  if (clean.startsWith('image/') || clean.startsWith('audio/') || clean.startsWith('video/')) return false
  if (
    clean === 'application/pdf' ||
    clean === 'application/octet-stream' ||
    clean === 'application/zip' ||
    clean === 'application/gzip' ||
    clean === 'application/x-gzip' ||
    clean === 'application/x-tar' ||
    clean === 'application/wasm'
  ) {
    return false
  }
  return (
    isAcpDecodableTextMime(clean, { extraMimes: extraDecodableTextMimes }) ||
    isDecodableInlineTextMime(clean) ||
    EXTRA_INLINE_TEXT_APP_MIMES.has(clean)
  )
}

export function inferPlainTextMimeFromFilename(filename) {
  if (typeof filename !== 'string' || !filename.trim()) return ''
  const base = filename.trim().split(/[\\/]/).pop() || ''
  const dot = base.lastIndexOf('.')
  if (dot <= 0 || dot === base.length - 1) return ''
  const ext = base.slice(dot + 1).toLowerCase()
  return PLAIN_TEXT_EXTENSIONS.has(ext) ? 'text/plain' : ''
}

/**
 * Strictly decode an inline base64 payload when `mimeType` is omitted (caller-verified)
 * or is a plain-text MIME. Enforces base64 grammar, pre-decode byte ceiling (anti-OOM),
 * and fatal UTF-8 validation.
 */
export function decodeInlinePlainTextBase64(
  rawData,
  mimeType = undefined,
  { maxBytes = MAX_INLINE_TEXT_DECODE_BYTES, extraDecodableTextMimes = null } = {},
) {
  const mime = mimeType === undefined ? '' : normalizeMediaMimeType(mimeType)
  if (mimeType !== undefined && !isInlinePlainTextMime(mime, { extraDecodableTextMimes })) {
    return { ok: false, reason: 'unsupported_mime', mime }
  }
  if (typeof rawData !== 'string') {
    return { ok: false, reason: 'invalid_base64', mime }
  }
  if (rawData === '') {
    return { ok: true, text: '', mime, bytes: 0 }
  }
  const clean = rawData.replace(/\s+/g, '')
  if (
    !clean ||
    clean.length < 2 ||
    clean.length % 4 === 1 ||
    !INLINE_TEXT_BASE64_RE.test(clean) ||
    (/[+/]/.test(clean) && /[-_]/.test(clean))
  ) {
    return { ok: false, reason: 'invalid_base64', mime }
  }
  const normalized = clean.includes('-') || clean.includes('_') ? clean.replace(/-/g, '+').replace(/_/g, '/') : clean
  const padLen = (4 - (normalized.length % 4)) % 4
  const padded = padLen ? normalized + '='.repeat(padLen) : normalized
  const paddingLen = padded.endsWith('==') ? 2 : padded.endsWith('=') ? 1 : 0
  const estimatedBytes = Math.floor((padded.length * 3) / 4) - paddingLen
  if (estimatedBytes > maxBytes) {
    return { ok: false, reason: 'too_large', mime, maxBytes, actualBytes: estimatedBytes }
  }
  let buf
  try {
    buf = Buffer.from(padded, 'base64')
  } catch {
    return { ok: false, reason: 'invalid_base64', mime }
  }
  if (buf.byteLength > maxBytes) {
    return { ok: false, reason: 'too_large', mime, maxBytes, actualBytes: buf.byteLength }
  }
  try {
    const text = UTF8_FATAL_DECODER.decode(buf)
    return { ok: true, text, mime, bytes: buf.byteLength }
  } catch {
    return { ok: false, reason: 'invalid_utf8', mime }
  }
}

export function decodeInlineTextDataUri(
  rawUrl,
  fallbackMime = '',
  filename = '',
  { extraDecodableTextMimes = null } = {},
) {
  if (typeof rawUrl !== 'string' || !rawUrl) return null
  const trimmed = rawUrl.trim()
  const m = /^data:([^,]*?)(;base64)?,([\s\S]*)$/i.exec(trimmed)
  if (m) {
    const mime = m[1] || fallbackMime || inferPlainTextMimeFromFilename(filename)
    if (!isInlinePlainTextMime(mime, { extraDecodableTextMimes })) return null
    if (m[2]) {
      const decoded = decodeInlinePlainTextBase64(m[3], mime, { extraDecodableTextMimes })
      return decoded.ok ? decoded.text : null
    }
    try {
      const text = decodeURIComponent(m[3])
      return Buffer.byteLength(text, 'utf8') <= MAX_INLINE_TEXT_DECODE_BYTES ? text : null
    } catch {
      return null
    }
  }
  const effectiveMime = fallbackMime || inferPlainTextMimeFromFilename(filename)
  if (isInlinePlainTextMime(effectiveMime, { extraDecodableTextMimes }) && !/^(?:https?|gs|file|s3):/i.test(trimmed)) {
    const decoded = decodeInlinePlainTextBase64(trimmed, effectiveMime, { extraDecodableTextMimes })
    return decoded.ok ? decoded.text : null
  }
  return null
}

/**
 * Check whether a JSON Schema `pattern` regex stays within the RE2-compatible
 * subset accepted by CRAGGemini / agy (no lookarounds, backreferences, atomic
 * groups, conditionals, or possessive quantifiers) (#1985).
 */
export function isRe2CompatibleRegex(pattern) {
  if (typeof pattern !== 'string' || !pattern) return false
  let inClass = false
  let classStart = -1
  let escaped = false
  for (let i = 0; i < pattern.length; i += 1) {
    const ch = pattern[i]
    if (escaped) {
      if (!inClass) {
        if (ch >= '1' && ch <= '9') return false
        if (ch === 'k' && pattern[i + 1] === '<') return false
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
      }
      continue
    }
    if (ch === '[') {
      inClass = true
      classStart = i + 1
      if (pattern[classStart] === '^') classStart += 1
      continue
    }
    if (ch === '(' && pattern[i + 1] === '?') {
      const next = pattern[i + 2]
      if (next === '=' || next === '!' || next === '>' || next === '(') return false
      if (next === '<' && (pattern[i + 3] === '=' || pattern[i + 3] === '!')) return false
    }
    if (ch === '+' && i > 0) {
      const prev = pattern[i - 1]
      if (prev === '*' || prev === '+' || prev === '?' || prev === '}') {
        let slashes = 0
        for (let j = i - 2; j >= 0 && pattern[j] === '\\'; j -= 1) slashes += 1
        if (slashes % 2 === 0) return false
      }
    }
  }
  return true
}

const STRIPPED_SCHEMA_EXTENSION_KEYS = new Set([
  '$schema',
  '$id',
  '$anchor',
  '$dynamicRef',
  '$dynamicAnchor',
  '$vocabulary',
  '$comment',
  'examples',
  'example',
  'deprecated',
  'readOnly',
  'writeOnly',
  'contentMediaType',
  'contentEncoding',
  'unevaluatedProperties',
  'unevaluatedItems',
  'dependentRequired',
  'dependentSchemas',
  'patternProperties',
  'propertyNames',
  'propertyOrdering',
])

const STANDARD_JSON_SCHEMA_TYPES = new Set(['string', 'number', 'integer', 'boolean', 'array', 'object', 'null'])

function normalizeWireSchemaTypeToken(raw) {
  if (typeof raw !== 'string') return null
  const lower = raw.trim().toLowerCase()
  if (STANDARD_JSON_SCHEMA_TYPES.has(lower)) return lower
  if (lower === 'float' || lower === 'double' || lower === 'decimal') return 'number'
  if (
    lower === 'int' ||
    lower === 'int32' ||
    lower === 'int64' ||
    lower === 'uint' ||
    lower === 'uint32' ||
    lower === 'uint64' ||
    lower === 'long' ||
    lower === 'short'
  ) {
    return 'integer'
  }
  if (lower === 'bool') return 'boolean'
  if (lower === 'str' || lower === 'text') return 'string'
  if (lower === 'dict' || lower === 'map' || lower === 'record') return 'object'
  if (lower === 'list' || lower === 'tuple' || lower === 'set') return 'array'
  if (lower === 'any') return ''
  return null
}

/**
 * Copy-on-write JSON Schema sanitizer for Antigravity native wire tool declarations.
 * Leaves already-valid schemas referentially identical (`schema === out`), while
 * stripping unsupported draft/vendor keywords, non-RE2 `pattern`s, `false` subschemas,
 * non-standard `type` aliases, and normalizing empty `{}` root tool parameter schemas.
 */
export function sanitizeWireToolSchema(schema, { isRoot = false, depth = 0 } = {}) {
  if (depth > 32) return schema
  if (typeof schema === 'boolean') return schema ? {} : undefined
  if (!isPlainObj(schema)) return isRoot ? { type: 'object', properties: {} } : schema
  const keys = Object.keys(schema)
  if (isRoot && keys.length === 0) {
    return { type: 'object', properties: {} }
  }

  let changed = false
  const out = {}
  for (const key of keys) {
    const val = schema[key]
    if (key.startsWith('x-') || STRIPPED_SCHEMA_EXTENSION_KEYS.has(key)) {
      changed = true
      continue
    }
    if (key === 'not' && isPlainObj(val) && Object.keys(val).length === 0) {
      changed = true
      continue
    }
    if (key === 'pattern') {
      if (!isRe2CompatibleRegex(val)) {
        changed = true
        continue
      }
      out[key] = val
      continue
    }
    if ((key === 'exclusiveMinimum' || key === 'exclusiveMaximum') && typeof val === 'number') {
      const bound = key === 'exclusiveMinimum' ? 'minimum' : 'maximum'
      changed = true
      if (schema[bound] === undefined) out[bound] = val
      continue
    }
    if (key === 'type') {
      if (typeof val === 'string') {
        const norm = normalizeWireSchemaTypeToken(val)
        if (norm === '') {
          changed = true
          continue
        }
        if (norm === 'null') {
          changed = true
          out.type = 'string'
          out.nullable = true
          continue
        }
        if (norm && norm !== val) {
          changed = true
          out.type = norm
          continue
        }
      } else if (Array.isArray(val)) {
        let arrChanged = false
        const mappedTypes = []
        let sawNull = false
        for (const item of val) {
          const norm = normalizeWireSchemaTypeToken(item)
          if (norm === '') {
            arrChanged = true
            continue
          }
          if (norm === 'null') {
            sawNull = true
            if (item !== 'null') arrChanged = true
            mappedTypes.push('null')
          } else if (norm) {
            if (norm !== item) arrChanged = true
            if (!mappedTypes.includes(norm)) mappedTypes.push(norm)
          } else {
            mappedTypes.push(item)
          }
        }
        const nonNull = mappedTypes.filter((t) => t !== 'null')
        if (nonNull.length === 0) {
          changed = true
          if (sawNull) {
            out.type = 'string'
            out.nullable = true
          }
          continue
        }
        if (arrChanged || mappedTypes.length !== val.length) {
          changed = true
          out.type = mappedTypes
          continue
        }
      }
      out.type = val
      continue
    }
    if ((key === 'properties' || key === '$defs' || key === 'definitions') && isPlainObj(val)) {
      let mapChanged = false
      const nextMap = {}
      for (const [pk, pv] of Object.entries(val)) {
        if (!pk) {
          mapChanged = true
          continue
        }
        if (typeof pv === 'boolean') {
          mapChanged = true
          if (pv) nextMap[pk] = {}
          continue
        }
        const cleanedSub = sanitizeWireToolSchema(pv, { isRoot: false, depth: depth + 1 })
        if (cleanedSub === undefined) {
          mapChanged = true
          continue
        }
        if (cleanedSub !== pv) mapChanged = true
        nextMap[pk] = cleanedSub
      }
      out[key] = mapChanged ? nextMap : val
      if (mapChanged) changed = true
      continue
    }
    if (
      key === 'items' ||
      key === 'additionalProperties' ||
      key === 'contains' ||
      key === 'if' ||
      key === 'then' ||
      key === 'else'
    ) {
      if (typeof val === 'boolean') {
        out[key] = val
        continue
      }
      if (Array.isArray(val)) {
        let listChanged = false
        const nextList = []
        for (const item of val) {
          const cleanedItem = sanitizeWireToolSchema(item, { isRoot: false, depth: depth + 1 })
          if (cleanedItem === undefined) {
            listChanged = true
            continue
          }
          if (cleanedItem !== item) listChanged = true
          nextList.push(cleanedItem)
        }
        out[key] = listChanged ? nextList : val
        if (listChanged) changed = true
        continue
      }
      if (isPlainObj(val)) {
        const cleanedSub = sanitizeWireToolSchema(val, { isRoot: false, depth: depth + 1 })
        if (cleanedSub !== val) changed = true
        if (cleanedSub !== undefined) out[key] = cleanedSub
        continue
      }
    }
    if ((key === 'anyOf' || key === 'oneOf' || key === 'allOf' || key === 'prefixItems') && Array.isArray(val)) {
      let listChanged = false
      const nextList = []
      for (const item of val) {
        const cleanedItem = sanitizeWireToolSchema(item, { isRoot: false, depth: depth + 1 })
        if (cleanedItem === undefined) {
          listChanged = true
          continue
        }
        if (cleanedItem !== item) listChanged = true
        nextList.push(cleanedItem)
      }
      if (listChanged) changed = true
      if (nextList.length) out[key] = listChanged ? nextList : val
      else changed = true
      continue
    }
    out[key] = val
  }

  if (Array.isArray(out.required)) {
    const hasExplicitProps = isPlainObj(out.properties)
    const deduped = orderedDistinctStringsLocal(
      out.required.filter((n) => typeof n === 'string' && (!hasExplicitProps || Object.hasOwn(out.properties, n))),
    )
    if (deduped.length === 0) {
      delete out.required
      changed = true
    } else if (deduped.length !== out.required.length || deduped.some((v, idx) => v !== out.required[idx])) {
      out.required = deduped
      changed = true
    }
  }

  if (
    isRoot &&
    out.type === undefined &&
    out.$ref === undefined &&
    out.anyOf === undefined &&
    out.oneOf === undefined &&
    out.allOf === undefined
  ) {
    out.type = 'object'
    if (out.properties === undefined) out.properties = {}
    changed = true
  }

  return changed ? out : schema
}

function cleanTurnUserString(
  text,
  {
    isFirstUserNoSystem,
    mode,
    preset = 'official_full',
    appliedRules,
    scopesTouched,
    escapeSlashes,
    replacementRules = null,
  },
) {
  if (typeof text !== 'string' || !text) return text
  let current = stripIllegalControlChars(text)
  if (current !== text) appliedRules.add('transport_control_chars')
  const afterBilling = stripVendorBillingLines(current)
  const billingRemoved = afterBilling !== current
  if (billingRemoved) {
    appliedRules.add('billing_header')
    current = afterBilling
  }
  let norm = normalizeContentPartText(current, {
    isFirstUserNoSystem,
    mode,
    appliedRules,
    scopesTouched,
    escapeSlashes,
  })
  if (mode !== 'off' && preset === 'official_full') {
    const deconflicted = deconflictHostReservedTags(norm, appliedRules)
    if (deconflicted !== norm) {
      scopesTouched.add('contents_envelope')
      norm = deconflicted
    }
  }
  if (replacementRules) {
    const replaced = applyCragGeminiReplacementRules(norm, replacementRules, {
      scope: 'all',
      appliedRules,
    })
    if (replaced !== norm) {
      scopesTouched.add('contents_replacement')
      norm = replaced
    }
  }
  const sanitized = sanitizeAcpUserText(norm, { escapeSlashes })
  if (!sanitized.trim() && billingRemoved) return '.'
  return sanitized
}

function applyInlineAnthropicToolMutations(tools, mutations) {
  if (!mutations.length) return tools
  let list = Array.isArray(tools) ? [...tools] : []
  for (const mut of mutations) {
    if (mut.kind === 'add' && isPlainObj(mut.tool)) {
      const name = typeof mut.tool.name === 'string' ? mut.tool.name : ''
      if (name) list = list.filter((t) => !(isPlainObj(t) && t.name === name))
      list.push(mut.tool)
    } else if (mut.kind === 'remove' && typeof mut.name === 'string' && mut.name) {
      list = list.filter((t) => !(isPlainObj(t) && t.name === mut.name))
    }
  }
  return list
}

function cleanMcpToolNameForMatch(rawName) {
  let s = String(rawName || '').trim()
  for (const prefix of ['mcp__craggemini__', 'mcp_craggemini_', 'mcp__crag__', 'mcp_crag_']) {
    if (s.startsWith(prefix) && s.length > prefix.length) {
      s = s.slice(prefix.length)
      break
    }
  }
  for (const prefix of ['default_api:', 'default_api.']) {
    if (s.startsWith(prefix) && s.length > prefix.length) {
      s = s.slice(prefix.length)
      break
    }
  }
  if (s.startsWith('_x_') && s.length > 3) s = s.slice(3)
  return s
}

function responsesToolChoiceIdentity(item) {
  if (!isPlainObj(item)) return ''
  if (item.type === 'computer_use_preview') return 'computer'
  if (['local_shell', 'shell', 'apply_patch', 'computer', 'tool_search'].includes(item.type)) return item.type
  const ns =
    typeof item.namespace === 'string' && item.namespace && item.namespace !== 'functions' ? item.namespace.trim() : ''
  const nm = String(item.name || item.function?.name || item.custom?.name || '').trim()
  if (!nm) return ''
  return JSON.stringify([ns, nm])
}

function filterResponsesToolsByAllowedSet(tools, allowedSet) {
  const next = []
  for (const tool of tools) {
    if (!isPlainObj(tool)) continue
    if (tool.type === 'namespace' && typeof tool.name === 'string' && Array.isArray(tool.tools)) {
      const ns = tool.name.trim()
      const keptChildren = tool.tools.filter((child) => {
        if (!isPlainObj(child)) return false
        const nm = String(
          child.type === 'custom'
            ? child.name || child.custom?.name || ''
            : (child.type === 'function' && isPlainObj(child.function) ? child.function.name : child.name) || '',
        ).trim()
        return nm && allowedSet.has(JSON.stringify([ns && ns !== 'functions' ? ns : '', nm]))
      })
      if (keptChildren.length) {
        next.push(keptChildren.length === tool.tools.length ? tool : { ...tool, tools: keptChildren })
      }
      continue
    }
    if (typeof tool.type === 'string' && (tool.type.startsWith('web_search') || tool.type === 'image_generation')) {
      next.push(tool)
      continue
    }
    if (tool.type === 'computer_use_preview' || tool.type === 'computer') {
      if (allowedSet.has('computer')) next.push(tool)
      continue
    }
    if (['local_shell', 'shell', 'apply_patch', 'tool_search'].includes(tool.type)) {
      if (allowedSet.has(tool.type)) next.push(tool)
      continue
    }
    const nm = String(
      tool.type === 'custom'
        ? tool.name || tool.custom?.name || ''
        : (tool.type === 'function' && isPlainObj(tool.function) ? tool.function.name : tool.name) || '',
    ).trim()
    if (nm && allowedSet.has(JSON.stringify(['', nm]))) next.push(tool)
  }
  return next
}

function normalizeClientToolsForAntigravity(
  body,
  { protocol, mode, appliedRules, scopesTouched, strippedFields, replacementRules = null },
) {
  const toolSchemasByName = new Map()
  const schemaKey = (name, namespace) =>
    protocol === 'openai-responses' ? responsesToolIdentity(name, namespace) : name
  let out = body
  const cleanDescription = (desc) => {
    if (typeof desc !== 'string' || !desc) return desc
    let next =
      mode === 'off'
        ? stripIllegalControlChars(desc)
        : normalizeSystemText(desc, { mode, deconflictHostTags: false, appliedRules })
    if (mode === 'off' && next !== desc) {
      appliedRules.add('transport_control_chars')
    }
    if (replacementRules) {
      next = applyCragGeminiReplacementRules(next, replacementRules, {
        scope: 'all',
        appliedRules,
      })
    }
    if (next !== desc) {
      scopesTouched.add('tools')
    }
    return next
  }
  const cleanRootToolSchema = (rawSchema) => {
    const cleaned = sanitizeWireToolSchema(rawSchema, { isRoot: true })
    return avoidAgyBridgeParamCollisions(cleaned, { clientSchema: rawSchema })
  }

  if (Array.isArray(out.tools)) {
    let toolsChanged = false
    const nextTools = []
    for (const entry of out.tools) {
      if (!isPlainObj(entry)) {
        nextTools.push(entry)
        continue
      }
      if (protocol === 'anthropic') {
        const typeLower = typeof entry.type === 'string' ? entry.type.trim().toLowerCase() : ''
        if (typeLower.startsWith('advisor')) {
          toolsChanged = true
          strippedFields?.add('tools.advisor')
          continue
        }
      }
      // Gemini functionDeclarations / function_declarations
      const rawFuncDecls = Array.isArray(entry.functionDeclarations)
        ? entry.functionDeclarations
        : Array.isArray(entry.function_declarations)
          ? entry.function_declarations
          : null
      if (rawFuncDecls) {
        let entryChanged = !Array.isArray(entry.functionDeclarations)
        const nextDecls = rawFuncDecls.map((decl) => {
          if (!isPlainObj(decl)) return decl
          let declChanged = false
          let nextDecl = decl
          const name = typeof decl.name === 'string' ? decl.name : ''
          const rawSchema = isPlainObj(decl.parameters)
            ? decl.parameters
            : isPlainObj(decl.parametersJsonSchema)
              ? decl.parametersJsonSchema
              : isPlainObj(decl.parameters_json_schema)
                ? decl.parameters_json_schema
                : null
          if (name && rawSchema) toolSchemasByName.set(schemaKey(name), rawSchema)
          if (decl.parameters !== undefined) {
            const safe = cleanRootToolSchema(decl.parameters)
            if (safe !== decl.parameters) {
              nextDecl = { ...nextDecl, parameters: safe }
              declChanged = true
            }
          }
          const jsonSchemaVal = decl.parametersJsonSchema ?? decl.parameters_json_schema
          if (jsonSchemaVal !== undefined) {
            const safe = cleanRootToolSchema(jsonSchemaVal)
            if (safe !== decl.parametersJsonSchema || decl.parameters_json_schema !== undefined) {
              nextDecl = { ...nextDecl, parametersJsonSchema: safe }
              delete nextDecl.parameters_json_schema
              declChanged = true
            }
          }
          if (typeof decl.description === 'string' && decl.description) {
            const nextDesc = cleanDescription(decl.description)
            if (nextDesc !== decl.description) {
              nextDecl = { ...nextDecl, description: nextDesc }
              declChanged = true
            }
          }
          if (declChanged) entryChanged = true
          return nextDecl
        })
        if (entryChanged) {
          toolsChanged = true
          const nextEntry = { ...entry, functionDeclarations: nextDecls }
          delete nextEntry.function_declarations
          nextTools.push(nextEntry)
        } else {
          nextTools.push(entry)
        }
        continue
      }
      // OpenAI Responses `namespace` wrapper
      if (entry.type === 'namespace' && Array.isArray(entry.tools)) {
        let nsChanged = false
        const nextChildren = entry.tools.map((child) => {
          if (!isPlainObj(child)) return child
          let childChanged = false
          let nextChild = child
          const childFn = child.type === 'function' && isPlainObj(child.function) ? child.function : null
          if (childFn) {
            const cName = typeof childFn.name === 'string' ? childFn.name : ''
            if (cName && isPlainObj(childFn.parameters))
              toolSchemasByName.set(schemaKey(cName, entry.name), childFn.parameters)
            let fnChanged = false
            let nextFn = childFn
            if (childFn.parameters !== undefined) {
              const safe = cleanRootToolSchema(childFn.parameters)
              if (safe !== childFn.parameters) {
                nextFn = { ...nextFn, parameters: safe }
                fnChanged = true
              }
            }
            if (typeof childFn.description === 'string' && childFn.description) {
              const nextDesc = cleanDescription(childFn.description)
              if (nextDesc !== childFn.description) {
                nextFn = { ...nextFn, description: nextDesc }
                fnChanged = true
              }
            }
            if (fnChanged) {
              nextChild = { ...child, function: nextFn }
              childChanged = true
            }
          } else {
            const cName = typeof child.name === 'string' ? child.name : ''
            if (cName && isPlainObj(child.parameters))
              toolSchemasByName.set(schemaKey(cName, entry.name), child.parameters)
            if (child.parameters !== undefined) {
              const safe = cleanRootToolSchema(child.parameters)
              if (safe !== child.parameters) {
                nextChild = { ...nextChild, parameters: safe }
                childChanged = true
              }
            }
            if (typeof child.description === 'string' && child.description) {
              const nextDesc = cleanDescription(child.description)
              if (nextDesc !== child.description) {
                nextChild = { ...nextChild, description: nextDesc }
                childChanged = true
              }
            }
          }
          if (childChanged) nsChanged = true
          return nextChild
        })
        if (nsChanged) {
          toolsChanged = true
          nextTools.push({ ...entry, tools: nextChildren })
        } else {
          nextTools.push(entry)
        }
        continue
      }
      // OpenAI Chat `{ type: 'function', function: { name, description, parameters } }`
      if (entry.type === 'function' && isPlainObj(entry.function)) {
        const fn = entry.function
        const name = typeof fn.name === 'string' ? fn.name : ''
        if (name && isPlainObj(fn.parameters)) toolSchemasByName.set(schemaKey(name), fn.parameters)
        let fnChanged = false
        let nextFn = fn
        if (fn.parameters !== undefined) {
          const safe = cleanRootToolSchema(fn.parameters)
          if (safe !== fn.parameters) {
            nextFn = { ...nextFn, parameters: safe }
            fnChanged = true
          }
        }
        if (typeof fn.description === 'string' && fn.description) {
          const nextDesc = cleanDescription(fn.description)
          if (nextDesc !== fn.description) {
            nextFn = { ...nextFn, description: nextDesc }
            fnChanged = true
          }
        }
        if (fnChanged) {
          toolsChanged = true
          nextTools.push({ ...entry, function: nextFn })
        } else {
          nextTools.push(entry)
        }
        continue
      }
      // Anthropic `{ name, description, input_schema }` or OpenAI Responses `{ type: 'function', name, description, parameters }`
      const name = typeof entry.name === 'string' ? entry.name : ''
      let entryChanged = false
      let nextEntry = entry
      if (entry.input_schema !== undefined) {
        if (name && isPlainObj(entry.input_schema)) toolSchemasByName.set(schemaKey(name), entry.input_schema)
        const safe = cleanRootToolSchema(entry.input_schema)
        if (safe !== entry.input_schema) {
          nextEntry = { ...nextEntry, input_schema: safe }
          entryChanged = true
        }
      }
      if (entry.parameters !== undefined) {
        if (name && isPlainObj(entry.parameters)) toolSchemasByName.set(schemaKey(name), entry.parameters)
        const safe = cleanRootToolSchema(entry.parameters)
        if (safe !== entry.parameters) {
          nextEntry = { ...nextEntry, parameters: safe }
          entryChanged = true
        }
      }
      if (typeof entry.description === 'string' && entry.description) {
        const nextDesc = cleanDescription(entry.description)
        if (nextDesc !== entry.description) {
          nextEntry = { ...nextEntry, description: nextDesc }
          entryChanged = true
        }
      }
      if (entryChanged) toolsChanged = true
      nextTools.push(nextEntry)
    }
    if (toolsChanged) out = { ...out, tools: nextTools }
  }

  if (Array.isArray(out.functions) && out.functions.length) {
    let fnsChanged = false
    const nextFns = out.functions.map((fn) => {
      if (!isPlainObj(fn)) return fn
      const name = typeof fn.name === 'string' ? fn.name : ''
      if (name && isPlainObj(fn.parameters)) toolSchemasByName.set(schemaKey(name), fn.parameters)
      let fnChanged = false
      let nextFn = fn
      if (fn.parameters !== undefined) {
        const safe = cleanRootToolSchema(fn.parameters)
        if (safe !== fn.parameters) {
          nextFn = { ...nextFn, parameters: safe }
          fnChanged = true
        }
      }
      if (typeof fn.description === 'string' && fn.description) {
        const nextDesc = cleanDescription(fn.description)
        if (nextDesc !== fn.description) {
          nextFn = { ...nextFn, description: nextDesc }
          fnChanged = true
        }
      }
      if (fnChanged) fnsChanged = true
      return nextFn
    })
    if (fnsChanged) out = { ...out, functions: nextFns }
  }

  // Normalize `tool_choice` / `toolConfig` across all 4 wire formats
  if (protocol === 'gemini') {
    const rawToolCfg = out.toolConfig ?? out.tool_config
    if (out.tool_config !== undefined) {
      out = { ...out }
      if (out.toolConfig === undefined) out.toolConfig = out.tool_config
      delete out.tool_config
    }
    if (isPlainObj(rawToolCfg)) {
      const rawFcc = rawToolCfg.functionCallingConfig ?? rawToolCfg.function_calling_config
      if (isPlainObj(rawFcc)) {
        const rawAllowed = rawFcc.allowedFunctionNames ?? rawFcc.allowed_function_names
        const allowedList = Array.isArray(rawAllowed)
          ? rawAllowed.filter((n) => typeof n === 'string' && n.trim())
          : null
        const rawMode = String(rawFcc.mode || '')
          .trim()
          .toUpperCase()
        const normMode =
          !rawMode || rawMode === 'MODE_UNSPECIFIED'
            ? allowedList && allowedList.length > 0
              ? 'ANY'
              : 'AUTO'
            : rawMode
        const hasDeclaredFuncs =
          Array.isArray(out.tools) &&
          out.tools.some((t) => Array.isArray(t?.functionDeclarations) && t.functionDeclarations.length > 0)
        if (!hasDeclaredFuncs && (normMode === 'AUTO' || normMode === 'NONE') && !(allowedList && allowedList.length)) {
          out = { ...out }
          delete out.toolConfig
        } else if (
          normMode !== rawFcc.mode ||
          rawToolCfg.function_calling_config !== undefined ||
          rawFcc.allowed_function_names !== undefined
        ) {
          const nextFcc = { ...rawFcc, mode: normMode }
          delete nextFcc.allowed_function_names
          if (allowedList) nextFcc.allowedFunctionNames = allowedList
          const nextTc = { ...rawToolCfg, functionCallingConfig: nextFcc }
          delete nextTc.function_calling_config
          out = { ...out, toolConfig: nextTc }
        }
      }
    }
    if (Array.isArray(out.tools) && out.tools.length === 0) {
      out = { ...out }
      delete out.tools
    }
  } else if (protocol === 'anthropic') {
    const hasTools = Array.isArray(out.tools) && out.tools.length > 0
    if (Array.isArray(out.tools) && out.tools.length === 0) {
      out = { ...out }
      delete out.tools
    }
    if (typeof out.tool_choice === 'string') {
      const lower = out.tool_choice.trim().toLowerCase()
      if (lower === 'auto' || lower === 'none') {
        out = { ...out }
        if (hasTools) out.tool_choice = { type: lower }
        else delete out.tool_choice
      } else if (lower === 'any' || lower === 'required') {
        out = { ...out, tool_choice: { type: 'any' } }
      }
    } else if (isPlainObj(out.tool_choice)) {
      const tc = out.tool_choice
      const tType = typeof tc.type === 'string' ? tc.type.trim().toLowerCase() : ''
      if (tType === 'required') {
        out = { ...out, tool_choice: { ...tc, type: 'any' } }
      } else if (tType === 'function' && isPlainObj(tc.function) && typeof tc.function.name === 'string') {
        const nextTc = { type: 'tool', name: tc.function.name }
        if (typeof tc.disable_parallel_tool_use === 'boolean') {
          nextTc.disable_parallel_tool_use = tc.disable_parallel_tool_use
        }
        out = { ...out, tool_choice: nextTc }
      } else if (!tType && isPlainObj(tc.function) && typeof tc.function.name === 'string') {
        out = { ...out, tool_choice: { type: 'tool', name: tc.function.name } }
      } else if (!hasTools && (tType === 'auto' || tType === 'none' || !tType)) {
        out = { ...out }
        delete out.tool_choice
      }
    }
  } else if (protocol === 'openai-chat') {
    const hasTools = Array.isArray(out.tools) && out.tools.length > 0
    const hasLegacyFns = Array.isArray(out.functions) && out.functions.length > 0
    if (Array.isArray(out.tools) && out.tools.length === 0 && out.tool_choice !== undefined) {
      const tc = out.tool_choice
      const lower =
        typeof tc === 'string'
          ? tc.trim().toLowerCase()
          : String(tc?.type || '')
              .trim()
              .toLowerCase()
      if (lower === 'auto' || lower === 'none') {
        out = { ...out }
        delete out.tool_choice
      }
    } else if (isPlainObj(out.tool_choice)) {
      const tc = out.tool_choice
      const tType = typeof tc.type === 'string' ? tc.type.trim().toLowerCase() : ''
      if (!tType && isPlainObj(tc.function) && typeof tc.function.name === 'string' && tc.function.name.trim()) {
        out = { ...out, tool_choice: { type: 'function', function: { name: tc.function.name.trim() } } }
      } else if (tType === 'any' || tType === 'required') {
        out = { ...out, tool_choice: 'required' }
      } else if (tType === 'auto' || tType === 'none') {
        out = { ...out }
        if (hasTools || hasLegacyFns) out.tool_choice = tType
        else delete out.tool_choice
      } else if (tType === 'tool' && typeof tc.name === 'string' && tc.name.trim()) {
        out = { ...out, tool_choice: { type: 'function', function: { name: tc.name.trim() } } }
      } else if (tType === 'allowed_tools') {
        const cfg = isPlainObj(tc.allowed_tools) ? tc.allowed_tools : tc
        const cMode = String(cfg.mode || 'auto')
          .trim()
          .toLowerCase()
        const items = Array.isArray(cfg.tools) ? cfg.tools : []
        const names = items
          .map((it) => String(it?.function?.name || it?.custom?.name || it?.name || '').trim())
          .filter(Boolean)
        if (names.length === 1 && cMode === 'required') {
          const single = items[0]
          if (single?.type === 'custom' && (single.custom?.name || single.name)) {
            out = {
              ...out,
              tool_choice: { type: 'custom', custom: { name: String(single.custom?.name || single.name).trim() } },
            }
          } else {
            out = { ...out, tool_choice: { type: 'function', function: { name: names[0] } } }
          }
        } else if (names.length > 0 && Array.isArray(out.tools)) {
          const allowSet = new Set(names)
          const filtered = out.tools.filter((t) => {
            if (!isPlainObj(t)) return false
            if (typeof t.type === 'string' && t.type.startsWith('web_search')) return true
            const nm = String(t.function?.name || t.custom?.name || t.name || '').trim()
            return nm && allowSet.has(nm)
          })
          out = {
            ...out,
            tools: filtered,
            tool_choice: cMode === 'required' ? 'required' : cMode === 'none' ? 'none' : 'auto',
          }
        }
      }
    } else if (typeof out.tool_choice === 'string' && !hasTools && !hasLegacyFns) {
      const lower = out.tool_choice.trim().toLowerCase()
      if (lower === 'auto' || lower === 'none') {
        out = { ...out }
        delete out.tool_choice
      }
    }
  } else if (protocol === 'openai-responses') {
    const hasTools = Array.isArray(out.tools) && out.tools.length > 0
    if (isPlainObj(out.tool_choice)) {
      const tc = out.tool_choice
      const tType = typeof tc.type === 'string' ? tc.type.trim().toLowerCase() : ''
      if (tType === 'any' || (tType === 'required' && !tc.name)) {
        out = { ...out, tool_choice: 'required' }
      } else if ((tType === 'auto' || tType === 'none') && !tc.name) {
        out = { ...out }
        if (hasTools) out.tool_choice = tType
        else delete out.tool_choice
      } else if (!tType && isPlainObj(tc.function) && typeof tc.function.name === 'string' && tc.function.name.trim()) {
        out = {
          ...out,
          tool_choice: {
            type: 'function',
            name: tc.function.name.trim(),
            ...(typeof tc.namespace === 'string' ? { namespace: tc.namespace } : {}),
          },
        }
      } else if (tType === 'allowed_tools') {
        const cMode = String(tc.mode || 'auto')
          .trim()
          .toLowerCase()
        const items = Array.isArray(tc.tools) ? tc.tools : []
        const identities = items.map(responsesToolChoiceIdentity).filter(Boolean)
        if (identities.length === 1 && cMode === 'required' && isPlainObj(items[0])) {
          out = { ...out, tool_choice: items[0] }
        } else if (identities.length > 0 && Array.isArray(out.tools)) {
          const allowSet = new Set(identities)
          out = {
            ...out,
            tools: filterResponsesToolsByAllowedSet(out.tools, allowSet),
            tool_choice: cMode === 'required' ? 'required' : cMode === 'none' ? 'none' : 'auto',
          }
        }
      }
    } else if (typeof out.tool_choice === 'string' && !hasTools) {
      const lower = out.tool_choice.trim().toLowerCase()
      if (lower === 'auto' || lower === 'none') {
        out = { ...out }
        delete out.tool_choice
      }
    }
  }

  return { body: out, toolSchemasByName }
}

const DISABLE_EFFORT_SET = new Set(['none', 'off', 'disabled', '0'])

function isDisableEffortString(val) {
  return (
    typeof val === 'string' &&
    DISABLE_EFFORT_SET.has(
      val
        .trim()
        .toLowerCase()
        .replace(/^thinking_level_/, ''),
    )
  )
}

function normalizeThinkingAndEffortForAntigravity(body, { protocol, targetModel, strippedFields }) {
  const modelStr = typeof targetModel === 'string' ? targetModel.trim() : ''
  if (!modelStr || !isPlainObj(body)) return body
  const profile = resolveGeminiModelFormatProfile(modelStr, { target: 'antigravity' })
  const th = profile.thinking
  let out = body
  let mutated = false
  const touch = () => {
    if (!mutated) {
      out = { ...out }
      mutated = true
    }
    return out
  }

  // 1. Target model does NOT support thinking at all (e.g. `gemini-3.1-flash-image` / `nano-banana-2`)
  if (!th.supported) {
    for (const key of ['thinking', 'thinking_budget', 'thinkingBudget', 'reasoning_effort', 'reasoning', 'effort']) {
      if (out[key] !== undefined) {
        touch()
        delete out[key]
        strippedFields?.add(key)
      }
    }
    if (isPlainObj(out.output_config) && out.output_config.effort !== undefined) {
      const nextOc = { ...out.output_config }
      delete nextOc.effort
      touch()
      if (Object.keys(nextOc).length) out.output_config = nextOc
      else delete out.output_config
      strippedFields?.add('output_config.effort')
    }
    if (Array.isArray(out.messages)) {
      let msgsChanged = false
      const nextMsgs = []
      for (const m of out.messages) {
        if (isPlainObj(m) && isPlainObj(m.output_config) && m.output_config.effort !== undefined) {
          msgsChanged = true
          const nextOc = { ...m.output_config }
          delete nextOc.effort
          const nextM = { ...m }
          if (Object.keys(nextOc).length) nextM.output_config = nextOc
          else delete nextM.output_config
          const mRole = typeof nextM.role === 'string' ? nextM.role.toLowerCase() : ''
          const emptyContent =
            nextM.content == null ||
            (typeof nextM.content === 'string' && !nextM.content.trim()) ||
            (Array.isArray(nextM.content) && nextM.content.length === 0)
          if ((mRole === 'system' || mRole === 'developer') && emptyContent && !nextM.output_config) {
            continue
          }
          nextMsgs.push(nextM)
          continue
        }
        nextMsgs.push(m)
      }
      if (msgsChanged) {
        touch()
        out.messages = nextMsgs
        strippedFields?.add('messages.output_config.effort')
      }
    }
    if (Array.isArray(out.input)) {
      let inputChanged = false
      const nextInput = []
      for (const item of out.input) {
        if (isPlainObj(item) && item.type === 'configuration_update') {
          inputChanged = true
          const nextItem = { ...item }
          delete nextItem.reasoning
          delete nextItem.effort
          const restKeys = Object.keys(nextItem).filter((k) => k !== 'type')
          if (restKeys.length > 0) nextInput.push(nextItem)
          continue
        }
        nextInput.push(item)
      }
      if (inputChanged) {
        touch()
        out.input = nextInput
      }
    }
    if (isPlainObj(out.extra_body)) {
      const eb = { ...out.extra_body }
      let ebChanged = false
      for (const k of ['thinking', 'thinking_budget', 'thinkingBudget', 'reasoning_effort']) {
        if (eb[k] !== undefined) {
          delete eb[k]
          ebChanged = true
        }
      }
      if (isPlainObj(eb.google)) {
        const g = { ...eb.google }
        if (g.thinking_config !== undefined || g.thinkingConfig !== undefined) {
          delete g.thinking_config
          delete g.thinkingConfig
          ebChanged = true
          if (Object.keys(g).length) eb.google = g
          else delete eb.google
        }
      }
      if (ebChanged) {
        touch()
        if (Object.keys(eb).length) out.extra_body = eb
        else delete out.extra_body
      }
    }
    for (const gcKey of ['generationConfig', 'generation_config']) {
      if (isPlainObj(out[gcKey])) {
        const gc = { ...out[gcKey] }
        if (gc.thinkingConfig !== undefined || gc.thinking_config !== undefined) {
          delete gc.thinkingConfig
          delete gc.thinking_config
          touch()
          if (Object.keys(gc).length) out[gcKey] = gc
          else delete out[gcKey]
          strippedFields?.add(`${gcKey}.thinkingConfig`)
        }
      }
    }
    return out
  }

  const claudeBaseKey = profile.base_id.replace(/-(?:thinking|minimal|low|medium|high|xhigh|extra-high|max)$/i, '')
  let claudeEntry = null
  if (profile.provider === 'anthropic') {
    const directEntry = getModelEntry(profile.base_id)
    claudeEntry = directEntry && !directEntry._heuristic ? directEntry : getModelEntry(claudeBaseKey)
  }
  const requiresAdaptive =
    claudeEntry?.capabilities?.requires_adaptive === true || claudeEntry?.params?.on_enabled === 'convert_to_adaptive'

  const clampSupportedEffort = (rawVal) => {
    if (typeof rawVal !== 'string' || !rawVal.trim()) return rawVal
    if (isDisableEffortString(rawVal)) return '__DISABLE__'
    const trimmedLower = rawVal.trim().toLowerCase()
    if (trimmedLower === 'auto' || trimmedLower === 'adaptive') {
      return th.default_effort && th.default_effort !== 'off' ? th.default_effort : 'low'
    }
    if (trimmedLower === 'max' && th.supported_efforts.includes('max')) return 'max'
    if (th.supported_efforts.length > 0) {
      return clampEffortToSupported(trimmedLower, th.supported_efforts)
    }
    return normalizeGeminiEffortToken(trimmedLower) || rawVal
  }

  // Extract caller's effort signal before stripping unsupported effort fields
  const callerEffortRaw =
    out.output_config?.effort ?? out.reasoning_effort ?? out.reasoning?.effort ?? out.effort ?? null

  // 2. Normalize `out.thinking` (`adaptive` / `enabled` / `disabled` + `budget_tokens`)
  if (isPlainObj(out.thinking)) {
    const tType = String(out.thinking.type || '')
      .trim()
      .toLowerCase()
    const rawBudget = out.thinking.budget_tokens ?? out.thinking.budgetTokens
    const numBudget = rawBudget != null && Number.isFinite(Number(rawBudget)) ? Math.round(Number(rawBudget)) : null
    const display =
      typeof out.thinking.display === 'string' && out.thinking.display.trim() ? out.thinking.display.trim() : undefined

    if (requiresAdaptive && (tType === 'enabled' || tType === 'disabled' || tType === 'adaptive')) {
      const desiredAdaptive = display ? { type: 'adaptive', display } : { type: 'adaptive' }
      if (
        out.thinking.type !== 'adaptive' ||
        out.thinking.budget_tokens !== undefined ||
        out.thinking.budgetTokens !== undefined
      ) {
        touch()
        out.thinking = desiredAdaptive
        if (numBudget != null && numBudget > 0 && th.supports_effort && !out.output_config?.effort) {
          const mappedEff = clampSupportedEffort(effortFromThinkingBudget(numBudget))
          if (mappedEff && mappedEff !== '__DISABLE__') {
            out.output_config = { ...(isPlainObj(out.output_config) ? out.output_config : {}), effort: mappedEff }
          }
        }
      }
    } else if (tType === 'adaptive') {
      if (!th.supports_adaptive) {
        touch()
        strippedFields?.add('thinking.adaptive')
        if (th.supports_enabled) {
          const fallbackB = Number(claudeEntry?.params?.thinking_fallback_budget) || 4096
          let resolvedBudget =
            numBudget != null && numBudget >= 1024
              ? numBudget
              : callerEffortRaw && !isDisableEffortString(String(callerEffortRaw))
                ? thinkingBudgetFromEffort(String(callerEffortRaw), {
                    minBudget: 1024,
                    maxBudget: th.budget_range?.max ?? 64000,
                  })
                : fallbackB
          const rawMaxTok = Number(out.max_tokens ?? out.max_completion_tokens ?? out.max_output_tokens)
          if (Number.isFinite(rawMaxTok) && rawMaxTok > 0) {
            const maxTok = Math.floor(rawMaxTok)
            if (maxTok <= 1024) {
              delete out.thinking
              resolvedBudget = null
            } else if (resolvedBudget >= maxTok) {
              resolvedBudget =
                numBudget != null && numBudget >= 1024
                  ? Math.max(1024, maxTok - 1)
                  : Math.max(1024, Math.min(fallbackB, Math.floor(maxTok / 2)))
            }
          }
          if (resolvedBudget != null) {
            out.thinking = {
              type: 'enabled',
              budget_tokens: resolvedBudget,
              ...(display ? { display } : {}),
            }
          }
        } else if (th.supports_effort) {
          delete out.thinking
          const eff = clampSupportedEffort(
            callerEffortRaw && !isDisableEffortString(String(callerEffortRaw))
              ? String(callerEffortRaw)
              : numBudget != null && numBudget > 0
                ? effortFromThinkingBudget(numBudget)
                : 'medium',
          )
          if (eff && eff !== '__DISABLE__') {
            if (protocol === 'openai-chat' && !out.reasoning_effort) out.reasoning_effort = eff
            else if (protocol === 'openai-responses' && !out.reasoning?.effort) {
              out.reasoning = { ...(isPlainObj(out.reasoning) ? out.reasoning : {}), effort: eff }
            }
          }
        } else {
          delete out.thinking
        }
      } else if (out.thinking.budget_tokens !== undefined || out.thinking.budgetTokens !== undefined) {
        // `adaptive` + `budget_tokens` is rejected by Anthropic schema; strip `budget_tokens` cleanly
        touch()
        const nextThinking = { ...out.thinking }
        delete nextThinking.budget_tokens
        delete nextThinking.budgetTokens
        out.thinking = nextThinking
        strippedFields?.add('thinking.budget_tokens')
        if (
          numBudget != null &&
          numBudget > 0 &&
          th.supports_effort &&
          !out.output_config?.effort &&
          !out.reasoning_effort &&
          !out.reasoning?.effort
        ) {
          const mappedEff = clampSupportedEffort(effortFromThinkingBudget(numBudget))
          if (mappedEff && mappedEff !== '__DISABLE__') {
            if (protocol === 'anthropic') {
              out.output_config = { ...(isPlainObj(out.output_config) ? out.output_config : {}), effort: mappedEff }
            } else if (protocol === 'openai-chat') {
              out.reasoning_effort = mappedEff
            }
          }
        }
      }
    } else if (tType === 'enabled' && numBudget === 0) {
      touch()
      out.thinking = { type: 'disabled' }
    }
  }

  // 3. Normalize `output_config.effort` (top-level & mid-turn)
  const normalizeOutputConfigObj = (oc) => {
    if (!isPlainObj(oc) || oc.effort === undefined) return { value: oc, changed: false, disabled: false }
    if (!th.supports_effort) {
      const nextOc = { ...oc }
      delete nextOc.effort
      return {
        value: Object.keys(nextOc).length ? nextOc : undefined,
        changed: true,
        disabled: isDisableEffortString(oc.effort),
      }
    }
    const clamped = clampSupportedEffort(oc.effort)
    if (clamped === '__DISABLE__') {
      const nextOc = { ...oc }
      delete nextOc.effort
      return { value: Object.keys(nextOc).length ? nextOc : undefined, changed: true, disabled: true }
    }
    if (clamped !== oc.effort) {
      return { value: { ...oc, effort: clamped }, changed: true, disabled: false }
    }
    return { value: oc, changed: false, disabled: false }
  }

  if (isPlainObj(out.output_config) && out.output_config.effort !== undefined) {
    const res = normalizeOutputConfigObj(out.output_config)
    if (res.changed) {
      touch()
      if (res.value === undefined) delete out.output_config
      else out.output_config = res.value
      if (res.disabled && protocol === 'anthropic' && !requiresAdaptive) {
        out.thinking = { type: 'disabled' }
      }
    }
  }
  if (Array.isArray(out.messages)) {
    let msgsChanged = false
    const nextMsgs = []
    for (const m of out.messages) {
      if (isPlainObj(m) && isPlainObj(m.output_config) && m.output_config.effort !== undefined) {
        const res = normalizeOutputConfigObj(m.output_config)
        if (res.changed) {
          msgsChanged = true
          const nextM = { ...m }
          if (res.value === undefined) delete nextM.output_config
          else nextM.output_config = res.value
          const mRole = typeof nextM.role === 'string' ? nextM.role.toLowerCase() : ''
          const emptyContent =
            nextM.content == null ||
            (typeof nextM.content === 'string' && !nextM.content.trim()) ||
            (Array.isArray(nextM.content) && nextM.content.length === 0)
          if ((mRole === 'system' || mRole === 'developer') && emptyContent && !nextM.output_config) {
            continue
          }
          nextMsgs.push(nextM)
          continue
        }
      }
      nextMsgs.push(m)
    }
    if (msgsChanged) {
      touch()
      out.messages = nextMsgs
    }
  }

  // 4. Normalize OpenAI `reasoning_effort`, `reasoning.effort`, and Responses `configuration_update`
  if (typeof out.reasoning_effort === 'string' && out.reasoning_effort.trim()) {
    if (!isDisableEffortString(out.reasoning_effort)) {
      const clamped = clampSupportedEffort(out.reasoning_effort)
      if (clamped && clamped !== '__DISABLE__' && clamped !== out.reasoning_effort) {
        touch()
        out.reasoning_effort = clamped
      }
    }
  }
  if (isPlainObj(out.reasoning) && typeof out.reasoning.effort === 'string' && out.reasoning.effort.trim()) {
    if (!isDisableEffortString(out.reasoning.effort)) {
      const clamped = clampSupportedEffort(out.reasoning.effort)
      if (clamped && clamped !== '__DISABLE__' && clamped !== out.reasoning.effort) {
        touch()
        out.reasoning = { ...out.reasoning, effort: clamped }
      }
    }
  }
  if (Array.isArray(out.input)) {
    let inChanged = false
    const nextInput = out.input.map((item) => {
      if (!isPlainObj(item) || item.type !== 'configuration_update') return item
      let itemMut = false
      let nextItem = item
      if (typeof item.effort === 'string' && !isDisableEffortString(item.effort)) {
        const clamped = clampSupportedEffort(item.effort)
        if (clamped && clamped !== '__DISABLE__' && clamped !== item.effort) {
          nextItem = { ...nextItem, effort: clamped }
          itemMut = true
        }
      }
      if (
        isPlainObj(item.reasoning) &&
        typeof item.reasoning.effort === 'string' &&
        !isDisableEffortString(item.reasoning.effort)
      ) {
        const clamped = clampSupportedEffort(item.reasoning.effort)
        if (clamped && clamped !== '__DISABLE__' && clamped !== item.reasoning.effort) {
          nextItem = { ...nextItem, reasoning: { ...item.reasoning, effort: clamped } }
          itemMut = true
        }
      }
      if (itemMut) inChanged = true
      return nextItem
    })
    if (inChanged) {
      touch()
      out.input = nextInput
    }
  }

  // 5. Normalize Gemini `generationConfig.thinkingConfig` (`level` vs `budget`)
  if (out.generation_config !== undefined) {
    touch()
    if (out.generationConfig === undefined) out.generationConfig = out.generation_config
    delete out.generation_config
  }
  if (isPlainObj(out.generationConfig)) {
    const rawGc = out.generationConfig
    const rawTc = rawGc.thinkingConfig ?? rawGc.thinking_config
    if (isPlainObj(rawTc)) {
      let tcChanged = rawGc.thinking_config !== undefined
      const nextTc = {}
      const rawInc = rawTc.includeThoughts ?? rawTc.include_thoughts
      const rawLvl = rawTc.thinkingLevel ?? rawTc.thinking_level
      const rawBgt = rawTc.thinkingBudget ?? rawTc.thinking_budget
      const numBgt = rawBgt != null && Number.isFinite(Number(rawBgt)) ? Math.round(Number(rawBgt)) : null
      if (
        rawTc.include_thoughts !== undefined ||
        rawTc.thinking_level !== undefined ||
        rawTc.thinking_budget !== undefined
      ) {
        tcChanged = true
      }

      const lvlDisabled = rawLvl != null && isDisableEffortString(String(rawLvl))
      const bgtDisabled = numBgt === 0

      if (th.mode === 'level') {
        if (lvlDisabled || bgtDisabled) {
          nextTc.thinkingLevel = 'low'
          nextTc.includeThoughts = false
          if (rawTc.thinkingLevel !== 'low' || rawTc.includeThoughts !== false || rawBgt !== undefined) tcChanged = true
        } else {
          if (typeof rawInc === 'boolean') nextTc.includeThoughts = rawInc
          const allowed = th.allowed_levels.length ? th.allowed_levels : th.supported_efforts
          if (typeof rawLvl === 'string' && rawLvl.trim()) {
            const clamped = allowed.length
              ? clampEffortToSupported(rawLvl, allowed)
              : normalizeGeminiEffortToken(rawLvl) || 'low'
            nextTc.thinkingLevel = clamped
            if (clamped !== rawLvl) tcChanged = true
          } else if (numBgt != null && numBgt > 0) {
            const mapped = effortFromThinkingBudget(numBgt)
            nextTc.thinkingLevel = allowed.length ? clampEffortToSupported(mapped, allowed) : mapped || 'low'
            tcChanged = true
          }
          if (rawBgt !== undefined) tcChanged = true
        }
      } else if (th.supports_budget) {
        if (lvlDisabled || bgtDisabled) {
          nextTc.thinkingBudget = 0
          if (rawInc === false) nextTc.includeThoughts = false
          if (rawBgt !== 0 || rawLvl !== undefined) tcChanged = true
        } else {
          if (typeof rawInc === 'boolean') nextTc.includeThoughts = rawInc
          if (numBgt != null && numBgt > 0) {
            const maxB = th.budget_range?.max ?? 24576
            const clampedB = Math.min(maxB, Math.max(1, numBgt))
            nextTc.thinkingBudget = clampedB
            if (clampedB !== rawBgt) tcChanged = true
          } else if (typeof rawLvl === 'string' && rawLvl.trim()) {
            nextTc.thinkingBudget = thinkingBudgetFromEffort(rawLvl, {
              minBudget: th.budget_range?.min ?? 0,
              maxBudget: th.budget_range?.max ?? 24576,
            })
            tcChanged = true
          }
          if (rawLvl !== undefined) tcChanged = true
        }
      }

      if (tcChanged) {
        touch()
        const nextGc = { ...rawGc }
        delete nextGc.thinking_config
        if (Object.keys(nextTc).length) nextGc.thinkingConfig = nextTc
        else delete nextGc.thinkingConfig
        if (Object.keys(nextGc).length) out.generationConfig = nextGc
        else delete out.generationConfig
      }
    }
  }

  return out
}

function rewriteSerializedToolArgs(rawArgs, schema) {
  if (!schema || !clientDeclaredAgyBridgeParam(schema, 'toolSummary')) return rawArgs
  if (isPlainObj(rawArgs)) return forwardAgyBridgeToolArgs(rawArgs, schema)
  if (typeof rawArgs === 'string' && rawArgs.trim()) {
    let parsed
    try {
      parsed = JSON.parse(rawArgs)
    } catch {
      return rawArgs
    }
    if (isPlainObj(parsed)) {
      const next = forwardAgyBridgeToolArgs(parsed, schema)
      if (next !== parsed) return JSON.stringify(next)
    }
  }
  return rawArgs
}

function formatHistoricalOrphanToolNote(label, rawText, isError = false) {
  const tag = label ? ` (${stripIllegalControlChars(String(label))})` : ''
  const prefix = isError ? `[Historical tool error${tag}]` : `[Historical tool result${tag}]`
  const body = stripIllegalControlChars(String(rawText || '')).trim()
  return body
    ? `${prefix}: ${body}`
    : `${prefix}: ${isError ? 'Tool execution failed with no output.' : 'Tool executed successfully.'}`
}

/**
 * Unified, idempotent pre-dispatch canonicalizer for all 4 inbound wire formats
 * targeting CRAGGemini (`antigravity`), running BEFORE passthrough vs IR fallback branching.
 */
export function canonicalizeInboundForAntigravity(
  protocol,
  rawBody,
  {
    policy = {},
    headers = {},
    targetSupportsAcpAdmission = false,
    escapeSlashes = false,
    observeUnknownFields = true,
    acpOverrides = null,
    targetProtocolCapabilities = null,
    model = null,
    publicModel = null,
    resolvedModel = null,
  } = {},
) {
  if (!isPlainObj(rawBody)) {
    return { body: rawBody, report: null, calibration: null, toolSchemasByName: new Map() }
  }

  const effectiveAcpPolicy = resolveEffectiveAgyAcpPolicy({
    routingOverrides: acpOverrides,
    targetProtocolCapabilities,
  })
  const effectiveAllowedBodyKeys = effectiveAcpPolicy.allowedBodyKeys
  const extraDecodableTextMimes = effectiveAcpPolicy.extraDecodableTextMimes

  const appliedRules = new Set()
  const scopesTouched = new Set()
  const strippedFields = new Set()
  const unknownTopFieldsObserved = new Set()
  let midTurnRemindersFolded = 0

  const preset = normalizeCragGeminiPersonaPreset(policy?.preset)
  const mode = normalizePromptNormalizationMode(policy?.normalization)
  const { inboundSystemPlacement, compiledReplacementRules, usedLegacyKeywordReplace } =
    resolveCragGeminiPolicyInputs(policy)
  const globalPrompt =
    typeof policy?.globalPrompt === 'string' ? stripIllegalControlChars(policy.globalPrompt).trim() : ''
  const applyAllText = (rawStr) => {
    const cleaned = stripIllegalControlChars(rawStr)
    if (!compiledReplacementRules) return cleaned
    const replaced = applyCragGeminiReplacementRules(cleaned, compiledReplacementRules, {
      scope: 'all',
      appliedRules,
    })
    if (replaced !== cleaned) scopesTouched.add('contents_replacement')
    return replaced
  }

  const systemOpts = {
    mode,
    preset,
    deconflictHostTags: preset === 'official_full' || targetSupportsAcpAdmission === true,
    appliedRules,
    replacementRules: compiledReplacementRules,
  }
  let hadInboundSystem = false
  let agyCliAutoStripped = isAgyCliRequest({ headers, systemText: '' })
  let effectivePlacement = agyCliAutoStripped ? 'strip' : inboundSystemPlacement
  if (agyCliAutoStripped) {
    appliedRules.add('inbound_system_agy_cli_strip')
  }
  const resolveStaticSystem = (rawInboundStatic) => {
    const trimmedRaw = typeof rawInboundStatic === 'string' ? rawInboundStatic.trim() : ''
    if (trimmedRaw) hadInboundSystem = true
    if (!agyCliAutoStripped && isAgyCliRequest({ headers, systemText: rawInboundStatic })) {
      agyCliAutoStripped = true
      effectivePlacement = 'strip'
      appliedRules.add('inbound_system_agy_cli_strip')
    }
    const resolvedSys = resolveStaticSystemAndAttachment(rawInboundStatic, {
      globalPrompt,
      inboundSystemPlacement: effectivePlacement,
      systemOpts,
      escapeSlashes,
      skipGlobalReplacement: usedLegacyKeywordReplace,
    })
    if (resolvedSys.strippedCallerText || agyCliAutoStripped) {
      if (!agyCliAutoStripped) appliedRules.add('inbound_system_strict_pure')
    }
    if (usedLegacyKeywordReplace && appliedRules.has('craggemini_replacement_rules')) {
      appliedRules.add('inbound_system_keyword_replace')
    }
    return resolvedSys
  }

  // 1. Recursive `cache_control` stripping + counting (copy-on-write)
  const cacheStats = { count: 0 }
  let out = { ...stripCacheControlDeep(rawBody, cacheStats) }
  if (cacheStats.count > 0) strippedFields.add('cache_control')

  // 2. Top-level inline tool mutations (`tool_addition` / `tool_removal`) on Anthropic
  if (protocol === 'anthropic' && (out.tool_addition != null || out.tool_removal != null)) {
    const topMuts = []
    if (Array.isArray(out.tool_addition)) {
      for (const t of out.tool_addition) topMuts.push({ kind: 'add', tool: t })
    } else if (isPlainObj(out.tool_addition)) {
      topMuts.push({ kind: 'add', tool: out.tool_addition })
    }
    if (Array.isArray(out.tool_removal)) {
      for (const r of out.tool_removal) {
        const name = typeof r === 'string' ? r : r?.name || r?.tool_name
        if (name) topMuts.push({ kind: 'remove', name })
      }
    } else if (typeof out.tool_removal === 'string') {
      topMuts.push({ kind: 'remove', name: out.tool_removal })
    } else if (isPlainObj(out.tool_removal)) {
      const name = out.tool_removal.name || out.tool_removal.tool_name
      if (name) topMuts.push({ kind: 'remove', name })
    }
    if (topMuts.length) out.tools = applyInlineAnthropicToolMutations(out.tools, topMuts)
    delete out.tool_addition
    delete out.tool_removal
    strippedFields.add('tool_mutation')
  }

  // 3. Normalize client tool schemas & descriptions + record original schemas for `toolSummary` restore
  const toolNorm = normalizeClientToolsForAntigravity(out, {
    protocol,
    mode,
    appliedRules,
    scopesTouched,
    strippedFields,
    replacementRules: compiledReplacementRules,
  })
  out = toolNorm.body
  const toolSchemasByName = toolNorm.toolSchemasByName

  // 3b. Capability-driven thinking / effort normalization against resolved target model SSOT
  const effectiveTargetModel =
    (typeof model === 'string' && model.trim()) ||
    (typeof resolvedModel === 'string' ? resolvedModel.trim() : resolvedModel?.upstreamModel) ||
    (typeof publicModel === 'string' && publicModel.trim()) ||
    (typeof out.model === 'string' && out.model.trim()) ||
    ''
  out = normalizeThinkingAndEffortForAntigravity(out, {
    protocol,
    targetModel: effectiveTargetModel,
    strippedFields,
  })

  const createWireToolCallTracker = () => {
    const openById = new Map()
    const consumedById = new Map()
    const openByName = new Map()
    const seenIds = new Set()
    let prevBatch = []

    const removeEntry = (entry) => {
      if (!entry) return
      if (entry.id) {
        openById.delete(entry.id)
        consumedById.set(entry.id, entry)
      }
      if (entry.normName && openByName.has(entry.normName)) {
        const q = openByName.get(entry.normName)
        const idx = q.indexOf(entry)
        if (idx >= 0) q.splice(idx, 1)
        if (!q.length) openByName.delete(entry.normName)
      }
      const pIdx = prevBatch.indexOf(entry)
      if (pIdx >= 0) prevBatch.splice(pIdx, 1)
    }

    return {
      startNewAssistantBatch() {
        prevBatch = []
      },
      collectReservedIds(ids) {
        const reserved = new Set()
        if (!ids) return reserved
        for (const raw of ids) {
          const clean = typeof raw === 'string' ? raw.trim() : ''
          if (clean && openById.has(clean)) reserved.add(clean)
        }
        return reserved
      },
      registerCall({ id, name, autoId = false, legacy = false, adoptId = null }) {
        const cleanId = typeof id === 'string' ? id.trim() : ''
        if (cleanId) {
          seenIds.add(cleanId)
          consumedById.delete(cleanId)
        }
        const normName = cleanMcpToolNameForMatch(name)
        const entry = { id: cleanId, name: String(name || ''), normName, autoId, legacy, adoptId }
        if (cleanId) openById.set(cleanId, entry)
        if (normName) {
          if (!openByName.has(normName)) openByName.set(normName, [])
          openByName.get(normName).push(entry)
        }
        prevBatch.push(entry)
        return entry
      },
      matchResult({ id, name, reservedExactIds = null }) {
        const rawId = typeof id === 'string' ? id.trim() : ''
        const normName = cleanMcpToolNameForMatch(name)
        if (rawId && openById.has(rawId)) {
          const matched = openById.get(rawId)
          removeEntry(matched)
          return { matched, canonicalId: matched.id, rewroteCall: false }
        }
        if (rawId && consumedById.has(rawId)) {
          const matched = consumedById.get(rawId)
          return { matched, canonicalId: matched.id, rewroteCall: false, duplicate: true }
        }
        const isEligible = (entry) => !(entry.id && reservedExactIds?.has(entry.id))
        let matched = null
        if (normName && openByName.has(normName) && openByName.get(normName).length > 0) {
          matched = openByName.get(normName).find(isEligible) || null
        } else if (!rawId && !normName && prevBatch.length > 0) {
          matched = prevBatch.find(isEligible) || null
        }
        if (!matched) return null
        removeEntry(matched)
        if (matched.autoId && rawId && !seenIds.has(rawId) && typeof matched.adoptId === 'function') {
          if (matched.id) consumedById.delete(matched.id)
          seenIds.add(rawId)
          matched.id = rawId
          matched.autoId = false
          consumedById.set(rawId, matched)
          matched.adoptId(rawId)
          return { matched, canonicalId: rawId, rewroteCall: true }
        }
        return { matched, canonicalId: matched.id, rewroteCall: false }
      },
    }
  }

  // 4. Protocol-specific `static_system` vs `turn_user_delta` split & normalization
  let finalStaticSystemText = ''
  let relocatedCallerSystemText = ''
  let strippedCallerSystemText = ''
  let systemRelocatedToUser = false
  let systemStripped = false
  let firstUserSample = ''

  if (protocol === 'anthropic') {
    const staticParts = []
    if (typeof out.system === 'string' && out.system.trim()) {
      staticParts.push(out.system)
    } else if (Array.isArray(out.system)) {
      for (const blk of out.system) {
        if (typeof blk === 'string' && blk.trim()) staticParts.push(blk)
        else if (isPlainObj(blk) && typeof blk.text === 'string' && blk.text.trim()) staticParts.push(blk.text)
      }
    }

    const normalizeInlineToolDef = (rawDef) => {
      if (!isPlainObj(rawDef)) return rawDef
      if (rawDef.type === 'tool_definition' && isPlainObj(rawDef.definition)) {
        const inner = normalizeInlineToolDef(rawDef.definition)
        return inner === rawDef.definition ? rawDef : { ...rawDef, definition: inner }
      }
      const normalized = normalizeClientToolsForAntigravity(
        { tools: [rawDef] },
        {
          protocol,
          mode,
          appliedRules,
          scopesTouched,
          strippedFields,
          replacementRules: compiledReplacementRules,
        },
      )
      const name = rawDef.type === 'function' ? rawDef.function?.name : rawDef.name
      if (typeof name === 'string' && name) toolSchemasByName.set(name, normalized.toolSchemasByName.get(name) || {})
      return normalized.body.tools[0] || rawDef
    }
    const normalizeInlineDirectiveBlock = (blk) => {
      if (!isPlainObj(blk)) return null
      if (blk.type === 'tool_addition') {
        const defKey = isPlainObj(blk.tool_definition) ? 'tool_definition' : isPlainObj(blk.tool) ? 'tool' : null
        const rawDef = defKey ? blk[defKey] : null
        if (rawDef) {
          const nextDef = normalizeInlineToolDef(rawDef)
          return nextDef === rawDef ? blk : { ...blk, [defKey]: nextDef }
        }
        if (Array.isArray(blk.tools)) {
          let changed = false
          const nextTools = blk.tools.map((t) => {
            const nt = normalizeInlineToolDef(t)
            if (nt !== t) changed = true
            return nt
          })
          return changed ? { ...blk, tools: nextTools } : blk
        }
        return typeof blk.name === 'string' && blk.name ? normalizeInlineToolDef(blk) : blk
      }
      if (blk.type === 'tool_removal') {
        for (const name of [
          blk.name,
          blk.tool_name,
          ...(Array.isArray(blk.names) ? blk.names : []),
          ...(Array.isArray(blk.tool_names) ? blk.tool_names : []),
          ...(Array.isArray(blk.tools) ? blk.tools.map((t) => (typeof t === 'string' ? t : t?.name)) : []),
        ]) {
          if (typeof name === 'string' && name) toolSchemasByName.delete(name)
        }
        return blk
      }
      if (blk.type === 'tool_reference' || blk.type === 'clear_at') {
        return blk
      }
      return null
    }
    // Apply mutations and rewrite history in order, before system folding.
    // Later definitions must not change earlier calls. The final map is kept
    // separately from rewritten history for this turn's response restoration.
    const rawMsgs = (Array.isArray(out.messages) ? out.messages : []).map((m) => {
      if (!isPlainObj(m) || !Array.isArray(m.content)) return m
      return {
        ...m,
        content: m.content.map((blk) => {
          const directive = normalizeInlineDirectiveBlock(blk)
          if (directive) return directive
          if (blk?.type === 'tool_use' && typeof blk.name === 'string' && isPlainObj(blk.input)) {
            const input = rewriteSerializedToolArgs(blk.input, toolSchemasByName.get(blk.name))
            if (input !== blk.input) return { ...blk, input }
          }
          return blk
        }),
      }
    })
    const splitAnthropicSystemTurn = (m) => {
      const directives = []
      const texts = []
      if (Array.isArray(m?.content)) {
        for (const blk of m.content) {
          if (isPlainObj(blk) && ['tool_addition', 'tool_removal', 'tool_reference', 'clear_at'].includes(blk.type)) {
            directives.push(blk)
            continue
          }
          if (isPlainObj(blk) && typeof blk.text === 'string' && blk.text.trim()) texts.push(blk.text)
          else if (typeof blk === 'string' && blk.trim()) texts.push(blk)
        }
      } else if (typeof m?.content === 'string' && m.content.trim()) {
        texts.push(m.content)
      }
      const hasDirective = directives.length > 0 || isPlainObj(m?.output_config)
      return { directives, texts, hasDirective }
    }

    const leadingDirectiveMsgs = []
    let leadIdx = 0
    while (leadIdx < rawMsgs.length) {
      const m = rawMsgs[leadIdx]
      const r = typeof m?.role === 'string' ? m.role.toLowerCase() : ''
      if (r !== 'system' && r !== 'developer') break
      // Keep at least 1 message if the entire array is plain-text system/developer
      const split = splitAnthropicSystemTurn(m)
      if (
        effectivePlacement === 'system' &&
        !split.hasDirective &&
        leadIdx + 1 >= rawMsgs.length &&
        leadIdx === 0 &&
        leadingDirectiveMsgs.length === 0
      ) {
        break
      }
      for (const t of split.texts) staticParts.push(t)
      if (split.hasDirective) {
        leadingDirectiveMsgs.push({
          ...m,
          role: 'system',
          content: split.directives,
        })
      }
      leadIdx += 1
    }

    const joinedStatic = staticParts.join('\n\n')
    const resolvedSys = resolveStaticSystem(joinedStatic)
    finalStaticSystemText = resolvedSys.finalStaticSystemText
    relocatedCallerSystemText = resolvedSys.relocatedCallerText
    strippedCallerSystemText = resolvedSys.strippedCallerText
    if (strippedCallerSystemText || agyCliAutoStripped) systemStripped = true
    const pendingUserAttachment = resolvedSys.attachmentText
    if (
      finalStaticSystemText !== joinedStatic.trim() ||
      leadIdx > 0 ||
      pendingUserAttachment ||
      strippedCallerSystemText ||
      agyCliAutoStripped
    ) {
      scopesTouched.add('system')
    }
    if (finalStaticSystemText) out.system = finalStaticSystemText
    else delete out.system

    // Fold mid-conversation system/developer messages into adjacent user turns (prefix-stable)
    const slicedMsgs = [...leadingDirectiveMsgs, ...rawMsgs.slice(leadIdx)]
    const foldedMsgs = []
    let pendingReminders = []
    const prependAnthropicReminders = (msgContent, reminders) => {
      const remBlocks = reminders.map((r) => ({ type: 'text', text: r }))
      if (typeof msgContent === 'string') {
        return [...remBlocks, ...(msgContent ? [{ type: 'text', text: msgContent }] : [])]
      }
      if (Array.isArray(msgContent)) return [...remBlocks, ...msgContent]
      return remBlocks
    }
    const appendAnthropicReminders = (msgContent, reminders) => {
      const remBlocks = reminders.map((r) => ({ type: 'text', text: r }))
      if (typeof msgContent === 'string') {
        return [...(msgContent ? [{ type: 'text', text: msgContent }] : []), ...remBlocks]
      }
      if (Array.isArray(msgContent)) return [...msgContent, ...remBlocks]
      return remBlocks
    }

    for (let i = 0; i < slicedMsgs.length; i += 1) {
      const m = slicedMsgs[i]
      if (!isPlainObj(m)) {
        foldedMsgs.push(m)
        continue
      }
      const role = typeof m.role === 'string' ? m.role.toLowerCase() : ''
      if (role === 'system' || role === 'developer') {
        const split = splitAnthropicSystemTurn(m)
        if (split.texts.length) {
          if (effectivePlacement === 'strip' || agyCliAutoStripped) {
            systemStripped = true
            scopesTouched.add('system')
            appliedRules.add(agyCliAutoStripped ? 'inbound_system_agy_cli_strip' : 'inbound_system_strict_pure')
          } else {
            const wrapped = wrapMidTurnSystemReminder(split.texts.join('\n\n'), {
              mode,
              appliedRules,
              replacementRules: compiledReplacementRules,
            })
            if (wrapped) {
              midTurnRemindersFolded += 1
              scopesTouched.add('contents_envelope')
              pendingReminders.push(wrapped)
            }
          }
        }
        if (split.hasDirective) {
          foldedMsgs.push({
            ...m,
            role: 'system',
            content: split.directives,
          })
        }
        continue
      }
      if (role === 'user' && pendingReminders.length) {
        foldedMsgs.push({ ...m, content: prependAnthropicReminders(m.content, pendingReminders) })
        pendingReminders = []
        continue
      }
      if (pendingReminders.length) {
        const prev = foldedMsgs[foldedMsgs.length - 1]
        if (isPlainObj(prev) && prev.role === 'user') {
          foldedMsgs[foldedMsgs.length - 1] = {
            ...prev,
            content: appendAnthropicReminders(prev.content, pendingReminders),
          }
        } else {
          foldedMsgs.push({ role: 'user', content: pendingReminders.map((r) => ({ type: 'text', text: r })) })
        }
        pendingReminders = []
      }
      foldedMsgs.push(m)
    }
    if (pendingReminders.length) {
      const prev = foldedMsgs[foldedMsgs.length - 1]
      if (isPlainObj(prev) && prev.role === 'user') {
        foldedMsgs[foldedMsgs.length - 1] = {
          ...prev,
          content: appendAnthropicReminders(prev.content, pendingReminders),
        }
      } else {
        foldedMsgs.push({ role: 'user', content: pendingReminders.map((r) => ({ type: 'text', text: r })) })
      }
      pendingReminders = []
    }

    const decodeAnthropicDocText = (source) => {
      if (!isPlainObj(source)) return null
      if (source.type === 'text' && typeof source.data === 'string') return source.data
      if (
        source.type === 'base64' &&
        typeof source.data === 'string' &&
        isInlinePlainTextMime(source.media_type, { extraDecodableTextMimes })
      ) {
        const res = decodeInlinePlainTextBase64(source.data, undefined, { extraDecodableTextMimes })
        return res.ok ? res.text : null
      }
      if (source.type === 'url' && typeof source.url === 'string' && source.url.trim().startsWith('data:')) {
        return decodeInlineTextDataUri(source.url, source.media_type, '', { extraDecodableTextMimes })
      }
      return null
    }

    const tracker = createWireToolCallTracker()
    const mappedMsgs = new Array(foldedMsgs.length)
    let seenFirstUser = false
    for (let msgIdx = 0; msgIdx < foldedMsgs.length; msgIdx += 1) {
      const m = foldedMsgs[msgIdx]
      if (!isPlainObj(m)) {
        mappedMsgs[msgIdx] = m
        continue
      }
      const isUser = m.role === 'user'
      const isAssistant = m.role === 'assistant'
      const isHistoricalTurn = msgIdx < foldedMsgs.length - 1
      if (isAssistant) tracker.startNewAssistantBatch()
      const isFirstUserNoSystem = isUser && !seenFirstUser && !finalStaticSystemText && !hadInboundSystem
      if (isUser) {
        seenFirstUser = true
        if (!firstUserSample) firstUserSample = extractTextFromGenericContent(m.content).slice(0, 2000)
      }
      const formatTurnText = (rawStr) =>
        isUser
          ? cleanTurnUserString(rawStr, {
              isFirstUserNoSystem,
              mode,
              preset,
              appliedRules,
              scopesTouched,
              escapeSlashes,
              replacementRules: compiledReplacementRules,
            })
          : applyAllText(rawStr)

      if (typeof m.content === 'string') {
        const nextText = formatTurnText(m.content)
        mappedMsgs[msgIdx] = nextText === m.content ? m : { ...m, content: nextText }
        continue
      }
      if (Array.isArray(m.content)) {
        const reservedExactIds = isUser
          ? tracker.collectReservedIds(
              m.content.filter((b) => isPlainObj(b) && b.type === 'tool_result').map((b) => b.tool_use_id),
            )
          : null
        let contentChanged = false
        const nextContent = []
        for (const blk of m.content) {
          if (!isPlainObj(blk)) {
            nextContent.push(blk)
            continue
          }
          if (blk.type === 'tool_addition') {
            nextContent.push(blk)
            continue
          }
          if (blk.type === 'document' && isPlainObj(blk.source)) {
            if (blk.source.type === 'content' && Array.isArray(blk.source.content)) {
              contentChanged = true
              for (const sub of blk.source.content) {
                if (isPlainObj(sub) && sub.type === 'text' && typeof sub.text === 'string') {
                  nextContent.push({ type: 'text', text: formatTurnText(sub.text) })
                } else if (isPlainObj(sub) && sub.type === 'document' && isPlainObj(sub.source)) {
                  const subDecoded = decodeAnthropicDocText(sub.source)
                  if (subDecoded !== null) nextContent.push({ type: 'text', text: formatTurnText(subDecoded || '.') })
                  else nextContent.push(sub)
                } else {
                  nextContent.push(sub)
                }
              }
              continue
            }
            const decodedDoc = decodeAnthropicDocText(blk.source)
            if (decodedDoc !== null) {
              contentChanged = true
              nextContent.push({ type: 'text', text: formatTurnText(decodedDoc || '.') })
              continue
            }
          }
          if (blk.type === 'thinking' && typeof blk.thinking === 'string') {
            const cleanThinking = stripIllegalControlChars(blk.thinking)
            if (cleanThinking !== blk.thinking) {
              contentChanged = true
              nextContent.push({ ...blk, thinking: cleanThinking })
              continue
            }
          } else if (blk.type === 'text' && typeof blk.text === 'string') {
            const nextText = formatTurnText(blk.text)
            if (nextText !== blk.text) {
              contentChanged = true
              nextContent.push({ ...blk, text: nextText })
              continue
            }
          } else if (blk.type === 'tool_use' && typeof blk.name === 'string') {
            let nextBlk = blk
            const rawId = typeof blk.id === 'string' ? blk.id.trim() : ''
            const autoId = !rawId
            const slotIdx = nextContent.length
            nextContent.push(nextBlk)
            const hostMsgIdx = msgIdx
            tracker.registerCall({
              id: rawId,
              name: blk.name,
              autoId,
              adoptId(adopted) {
                const hostMsg = mappedMsgs[hostMsgIdx]
                if (hostMsg && Array.isArray(hostMsg.content) && isPlainObj(hostMsg.content[slotIdx])) {
                  const clonedArr = [...hostMsg.content]
                  clonedArr[slotIdx] = { ...clonedArr[slotIdx], id: adopted }
                  mappedMsgs[hostMsgIdx] = { ...hostMsg, content: clonedArr }
                }
              },
            })
            continue
          } else if (blk.type === 'tool_result') {
            let nextBlk = blk
            let extractedText = ''
            const preservedMediaSubs = []
            if (typeof blk.content === 'string') {
              const cleanOut = applyAllText(blk.content)
              extractedText = cleanOut
              const finalOut = cleanOut.trim()
                ? cleanOut
                : blk.is_error === true
                  ? 'Tool execution failed with no output.'
                  : 'Command executed successfully.'
              if (finalOut !== blk.content) {
                contentChanged = true
                nextBlk = { ...nextBlk, content: finalOut }
              }
            } else if (Array.isArray(blk.content)) {
              let subChanged = false
              const textPieces = []
              const nextSub = []
              for (const sub of blk.content) {
                if (isPlainObj(sub) && sub.type === 'document' && isPlainObj(sub.source)) {
                  const decodedSub = decodeAnthropicDocText(sub.source)
                  if (decodedSub !== null) {
                    subChanged = true
                    const cleanDoc = applyAllText(decodedSub) || '.'
                    textPieces.push(cleanDoc)
                    nextSub.push({ type: 'text', text: cleanDoc })
                    continue
                  }
                  preservedMediaSubs.push(sub)
                } else if (isPlainObj(sub) && sub.type === 'image') {
                  preservedMediaSubs.push(sub)
                } else if (isPlainObj(sub) && sub.type === 'tool_reference' && typeof sub.tool_name === 'string') {
                  // worker 的 tool_result 不接受 tool_reference 块（400），与 IR 路径（gemini-convert.mjs）一样折成文本。
                  subChanged = true
                  const line = `Tool reference: ${sub.tool_name}`
                  textPieces.push(line)
                  nextSub.push({ type: 'text', text: line })
                  continue
                } else if (isPlainObj(sub) && typeof sub.text === 'string') {
                  const cleanSub = applyAllText(sub.text)
                  textPieces.push(cleanSub)
                  if (cleanSub !== sub.text) {
                    subChanged = true
                    nextSub.push({ ...sub, text: cleanSub })
                    continue
                  }
                }
                nextSub.push(sub)
              }
              extractedText = textPieces.join('\n')
              if (!extractedText.trim() && preservedMediaSubs.length === 0 && nextSub.length === 0) {
                subChanged = true
                const fallback =
                  blk.is_error === true ? 'Tool execution failed with no output.' : 'Command executed successfully.'
                extractedText = fallback
                nextSub.push({ type: 'text', text: fallback })
              }
              if (subChanged) {
                contentChanged = true
                nextBlk = { ...nextBlk, content: nextSub }
              }
            }
            const rawUseId = typeof nextBlk.tool_use_id === 'string' ? nextBlk.tool_use_id.trim() : ''
            const match = tracker.matchResult({ id: rawUseId, name: nextBlk.name || '', reservedExactIds })
            if (match) {
              if (match.canonicalId && match.canonicalId !== nextBlk.tool_use_id) {
                contentChanged = true
                nextBlk = { ...nextBlk, tool_use_id: match.canonicalId }
              }
              nextContent.push(nextBlk)
              continue
            }
            if (isHistoricalTurn) {
              contentChanged = true
              nextContent.push({
                type: 'text',
                text: formatHistoricalOrphanToolNote(rawUseId, extractedText, nextBlk.is_error === true),
              })
              for (const mediaSub of preservedMediaSubs) nextContent.push(mediaSub)
              continue
            }
            nextContent.push(nextBlk)
            continue
          }
          nextContent.push(blk)
        }
        if (isUser) {
          const hasMedia = nextContent.some((b) => isPlainObj(b) && (b.type === 'image' || b.type === 'document'))
          const hasToolResult = nextContent.some((b) => isPlainObj(b) && b.type === 'tool_result')
          const hasNonEmptyText = nextContent.some(
            (b) => isPlainObj(b) && b.type === 'text' && typeof b.text === 'string' && b.text.trim(),
          )
          if (hasMedia && !hasToolResult && !hasNonEmptyText) {
            contentChanged = true
            const filtered = nextContent.filter(
              (b) => !(isPlainObj(b) && b.type === 'text' && typeof b.text === 'string' && !b.text.trim()),
            )
            filtered.push({ type: 'text', text: '.' })
            mappedMsgs[msgIdx] = { ...m, content: filtered }
            continue
          }
        }
        mappedMsgs[msgIdx] = contentChanged ? { ...m, content: nextContent } : m
        continue
      }
      mappedMsgs[msgIdx] = m
    }
    if (pendingUserAttachment) {
      const attached = appendAttachmentToFirstUser('anthropic', mappedMsgs, pendingUserAttachment)
      out.messages = attached.value
      if (attached.changed) {
        systemRelocatedToUser = true
        scopesTouched.add('contents_envelope')
      }
    } else {
      out.messages = mappedMsgs
    }
  } else if (protocol === 'openai-chat') {
    const rawMsgs = Array.isArray(out.messages) ? out.messages : []
    const staticParts = []
    let leadIdx = 0
    while (leadIdx < rawMsgs.length) {
      const m = rawMsgs[leadIdx]
      const r = typeof m?.role === 'string' ? m.role.toLowerCase() : ''
      if (r !== 'system' && r !== 'developer') break
      if (effectivePlacement === 'system' && leadIdx + 1 >= rawMsgs.length && leadIdx === 0) break
      const txt = extractTextFromGenericContent(m.content)
      if (txt.trim()) staticParts.push(txt)
      leadIdx += 1
    }

    const joinedStatic = staticParts.join('\n\n')
    const resolvedSys = resolveStaticSystem(joinedStatic)
    finalStaticSystemText = resolvedSys.finalStaticSystemText
    relocatedCallerSystemText = resolvedSys.relocatedCallerText
    strippedCallerSystemText = resolvedSys.strippedCallerText
    if (strippedCallerSystemText || agyCliAutoStripped) systemStripped = true
    const pendingUserAttachment = resolvedSys.attachmentText
    if (
      finalStaticSystemText !== joinedStatic.trim() ||
      pendingUserAttachment ||
      strippedCallerSystemText ||
      agyCliAutoStripped
    ) {
      scopesTouched.add('system')
    }

    const slicedMsgs = rawMsgs.slice(leadIdx)
    const foldedMsgs = []
    let pendingReminders = []
    const mergeChatReminder = (msgContent, reminders, prepend) => {
      const joined = reminders.join('\n\n')
      if (typeof msgContent === 'string' || msgContent == null) {
        const base = msgContent || ''
        return base ? (prepend ? `${joined}\n\n${base}` : `${base}\n\n${joined}`) : joined
      }
      if (Array.isArray(msgContent)) {
        const remParts = reminders.map((r) => ({ type: 'text', text: r }))
        return prepend ? [...remParts, ...msgContent] : [...msgContent, ...remParts]
      }
      return msgContent
    }

    for (let i = 0; i < slicedMsgs.length; i += 1) {
      const m = slicedMsgs[i]
      if (!isPlainObj(m)) {
        foldedMsgs.push(m)
        continue
      }
      const role = typeof m.role === 'string' ? m.role.toLowerCase() : ''
      if (role === 'system' || role === 'developer') {
        if (effectivePlacement === 'strip' || agyCliAutoStripped) {
          systemStripped = true
          scopesTouched.add('system')
          appliedRules.add(agyCliAutoStripped ? 'inbound_system_agy_cli_strip' : 'inbound_system_strict_pure')
          continue
        }
        const wrapped = wrapMidTurnSystemReminder(extractTextFromGenericContent(m.content), {
          mode,
          appliedRules,
          replacementRules: compiledReplacementRules,
        })
        if (wrapped) {
          midTurnRemindersFolded += 1
          scopesTouched.add('contents_envelope')
          pendingReminders.push(wrapped)
        }
        continue
      }
      if (role === 'user' && pendingReminders.length) {
        foldedMsgs.push({ ...m, content: mergeChatReminder(m.content, pendingReminders, true) })
        pendingReminders = []
        continue
      }
      if (pendingReminders.length) {
        const prev = foldedMsgs[foldedMsgs.length - 1]
        if (isPlainObj(prev) && prev.role === 'user') {
          foldedMsgs[foldedMsgs.length - 1] = {
            ...prev,
            content: mergeChatReminder(prev.content, pendingReminders, false),
          }
        } else {
          foldedMsgs.push({ role: 'user', content: pendingReminders.join('\n\n') })
        }
        pendingReminders = []
      }
      foldedMsgs.push(m)
    }
    if (pendingReminders.length) {
      const prev = foldedMsgs[foldedMsgs.length - 1]
      if (isPlainObj(prev) && prev.role === 'user') {
        foldedMsgs[foldedMsgs.length - 1] = {
          ...prev,
          content: mergeChatReminder(prev.content, pendingReminders, false),
        }
      } else {
        foldedMsgs.push({ role: 'user', content: pendingReminders.join('\n\n') })
      }
      pendingReminders = []
    }

    const hasLaterNonToolTurn = new Array(foldedMsgs.length).fill(false)
    let seenNonToolFromRight = false
    for (let i = foldedMsgs.length - 1; i >= 0; i -= 1) {
      hasLaterNonToolTurn[i] = seenNonToolFromRight
      const r = typeof foldedMsgs[i]?.role === 'string' ? foldedMsgs[i].role.toLowerCase() : ''
      if (r && r !== 'tool' && r !== 'function') seenNonToolFromRight = true
    }

    const tracker = createWireToolCallTracker()
    const cleanedTurns = new Array(foldedMsgs.length)
    let seenFirstUser = false
    for (let msgIdx = 0; msgIdx < foldedMsgs.length; msgIdx += 1) {
      const m = foldedMsgs[msgIdx]
      if (!isPlainObj(m)) {
        cleanedTurns[msgIdx] = m
        continue
      }
      const role = typeof m.role === 'string' ? m.role.toLowerCase() : ''
      const isUser = role === 'user'
      const isAssistant = role === 'assistant'
      const isTool = role === 'tool' || role === 'function'
      if (isAssistant) tracker.startNewAssistantBatch()
      const isFirstUserNoSystem = isUser && !seenFirstUser && !finalStaticSystemText && !hadInboundSystem
      if (isUser) {
        seenFirstUser = true
        if (!firstUserSample) firstUserSample = extractTextFromGenericContent(m.content).slice(0, 2000)
      }
      const formatTurnText = (rawStr) =>
        isUser
          ? cleanTurnUserString(rawStr, {
              isFirstUserNoSystem,
              mode,
              preset,
              appliedRules,
              scopesTouched,
              escapeSlashes,
              replacementRules: compiledReplacementRules,
            })
          : applyAllText(rawStr)

      let nextMsg = m
      if (isAssistant && typeof nextMsg.reasoning_content === 'string') {
        const cleanRc = stripIllegalControlChars(nextMsg.reasoning_content)
        if (cleanRc !== nextMsg.reasoning_content) nextMsg = { ...nextMsg, reasoning_content: cleanRc }
      }
      if (isAssistant && typeof nextMsg.refusal === 'string') {
        const cleanRef = stripIllegalControlChars(nextMsg.refusal)
        if (cleanRef !== nextMsg.refusal) nextMsg = { ...nextMsg, refusal: cleanRef }
      }

      if (typeof nextMsg.content === 'string') {
        const nextText = formatTurnText(nextMsg.content)
        if (isTool && !nextText.trim()) {
          const fallback =
            nextMsg.is_error === true || nextMsg.isError === true
              ? 'Tool execution failed with no output.'
              : 'Command executed successfully.'
          nextMsg = { ...nextMsg, content: fallback }
        } else if (nextText !== nextMsg.content) {
          nextMsg = { ...nextMsg, content: nextText }
        }
      } else if (Array.isArray(nextMsg.content)) {
        let cChanged = false
        let nextContent = nextMsg.content.map((part) => {
          if (isPlainObj(part) && part.type === 'file' && isPlainObj(part.file)) {
            const decoded = decodeInlineTextDataUri(
              part.file.file_data || part.file.data,
              part.file.media_type || part.file.mime_type,
              part.file.filename,
              { extraDecodableTextMimes },
            )
            if (decoded !== null) {
              cChanged = true
              return { type: 'text', text: formatTurnText(decoded || '.') }
            }
          }
          if (isPlainObj(part) && typeof part.text === 'string') {
            const nextText = formatTurnText(part.text)
            if (nextText !== part.text) {
              cChanged = true
              return { ...part, text: nextText }
            }
          }
          return part
        })
        if (isUser) {
          const hasMedia = nextContent.some(
            (p) =>
              isPlainObj(p) &&
              (p.type === 'image_url' || p.type === 'input_image' || p.type === 'input_audio' || p.type === 'file'),
          )
          const hasNonEmptyText = nextContent.some(
            (p) =>
              isPlainObj(p) &&
              (p.type === 'text' || p.type === 'input_text') &&
              typeof p.text === 'string' &&
              p.text.trim(),
          )
          if (hasMedia && !hasNonEmptyText) {
            cChanged = true
            nextContent = nextContent.filter(
              (p) => !(isPlainObj(p) && (p.type === 'text' || p.type === 'input_text') && !String(p.text || '').trim()),
            )
            nextContent.push({ type: 'text', text: '.' })
          }
        }
        if (cChanged) nextMsg = { ...nextMsg, content: nextContent }
      }

      if (Array.isArray(nextMsg.tool_calls)) {
        let tcChanged = false
        const hostMsgIdx = msgIdx
        const nextTcs = nextMsg.tool_calls.map((tc, tcSlot) => {
          if (!isPlainObj(tc)) return tc
          let curTc = tc
          const fnName = curTc.function?.name || curTc.custom?.name || curTc.name || ''
          const rawId = typeof curTc.id === 'string' ? curTc.id.trim() : ''
          const autoId = !rawId
          if (isPlainObj(curTc.function) && typeof curTc.function.name === 'string') {
            const schema = toolSchemasByName.get(curTc.function.name)
            const nextArgs = rewriteSerializedToolArgs(curTc.function.arguments, schema)
            if (nextArgs !== curTc.function.arguments) {
              tcChanged = true
              curTc = { ...curTc, function: { ...curTc.function, arguments: nextArgs } }
            }
          }
          tracker.registerCall({
            id: rawId,
            name: fnName,
            autoId,
            adoptId(adopted) {
              const hostMsg = cleanedTurns[hostMsgIdx]
              if (hostMsg && Array.isArray(hostMsg.tool_calls) && isPlainObj(hostMsg.tool_calls[tcSlot])) {
                const clonedTcs = [...hostMsg.tool_calls]
                clonedTcs[tcSlot] = { ...clonedTcs[tcSlot], id: adopted }
                cleanedTurns[hostMsgIdx] = { ...hostMsg, tool_calls: clonedTcs }
              }
            },
          })
          return curTc
        })
        if (tcChanged) nextMsg = { ...nextMsg, tool_calls: nextTcs }
      }

      if (isPlainObj(nextMsg.function_call) && typeof nextMsg.function_call.name === 'string') {
        const schema = toolSchemasByName.get(nextMsg.function_call.name)
        const nextArgs = rewriteSerializedToolArgs(nextMsg.function_call.arguments, schema)
        if (nextArgs !== nextMsg.function_call.arguments) {
          nextMsg = { ...nextMsg, function_call: { ...nextMsg.function_call, arguments: nextArgs } }
        }
        tracker.registerCall({
          id: '',
          name: nextMsg.function_call.name,
          legacy: true,
        })
      }

      if (isTool) {
        const batchToolIds = []
        for (let k = msgIdx; k < foldedMsgs.length; k += 1) {
          const km = foldedMsgs[k]
          const kr = typeof km?.role === 'string' ? km.role.toLowerCase() : ''
          if (kr !== 'tool' && kr !== 'function') break
          const kid =
            typeof km.tool_call_id === 'string' && km.tool_call_id.trim()
              ? km.tool_call_id.trim()
              : typeof km.id === 'string'
                ? km.id.trim()
                : ''
          if (kid) batchToolIds.push(kid)
        }
        const reservedExactIds = tracker.collectReservedIds(batchToolIds)
        const rawToolId =
          typeof nextMsg.tool_call_id === 'string' && nextMsg.tool_call_id.trim()
            ? nextMsg.tool_call_id.trim()
            : typeof nextMsg.id === 'string'
              ? nextMsg.id.trim()
              : ''
        const rawToolName = typeof nextMsg.name === 'string' ? nextMsg.name.trim() : ''
        const match = tracker.matchResult({ id: rawToolId, name: rawToolName, reservedExactIds })
        if (match) {
          if (
            !match.matched.legacy &&
            role === 'tool' &&
            match.canonicalId &&
            match.canonicalId !== nextMsg.tool_call_id
          ) {
            nextMsg = { ...nextMsg, tool_call_id: match.canonicalId }
          }
        } else if (hasLaterNonToolTurn[msgIdx]) {
          const extracted = extractTextFromGenericContent(nextMsg.content)
          const note = formatHistoricalOrphanToolNote(
            rawToolName || rawToolId,
            extracted,
            nextMsg.is_error === true || nextMsg.isError === true,
          )
          const mediaParts = Array.isArray(nextMsg.content)
            ? nextMsg.content.filter(
                (p) =>
                  isPlainObj(p) &&
                  (p.type === 'image_url' || p.type === 'input_image' || p.type === 'input_audio' || p.type === 'file'),
              )
            : []
          nextMsg = mediaParts.length
            ? { role: 'user', content: [{ type: 'text', text: note }, ...mediaParts] }
            : { role: 'user', content: note }
        }
      }

      cleanedTurns[msgIdx] = nextMsg
    }

    let finalTurns = cleanedTurns
    if (pendingUserAttachment) {
      const attached = appendAttachmentToFirstUser('openai-chat', cleanedTurns, pendingUserAttachment)
      finalTurns = attached.value
      if (attached.changed) {
        systemRelocatedToUser = true
        scopesTouched.add('contents_envelope')
      }
    }

    out.messages = finalStaticSystemText
      ? [{ role: 'system', content: finalStaticSystemText }, ...finalTurns]
      : finalTurns
  } else if (protocol === 'openai-responses') {
    const staticParts = []
    if (typeof out.instructions === 'string' && out.instructions.trim()) {
      staticParts.push(out.instructions)
    }

    let slicedInput = out.input
    let leadIdx = 0
    if (Array.isArray(out.input)) {
      const items = out.input
      while (leadIdx < items.length) {
        const it = items[leadIdx]
        const r = typeof it?.role === 'string' ? it.role.toLowerCase() : ''
        if (r !== 'system' && r !== 'developer') break
        if (effectivePlacement === 'system' && leadIdx + 1 >= items.length && leadIdx === 0) break
        const txt = extractTextFromGenericContent(it.content)
        if (txt.trim()) staticParts.push(txt)
        leadIdx += 1
      }
      slicedInput = items.slice(leadIdx)
    }

    const joinedStatic = staticParts.join('\n\n')
    const resolvedSys = resolveStaticSystem(joinedStatic)
    finalStaticSystemText = resolvedSys.finalStaticSystemText
    relocatedCallerSystemText = resolvedSys.relocatedCallerText
    strippedCallerSystemText = resolvedSys.strippedCallerText
    if (strippedCallerSystemText || agyCliAutoStripped) systemStripped = true
    const pendingUserAttachment = resolvedSys.attachmentText
    if (
      finalStaticSystemText !== (typeof out.instructions === 'string' ? out.instructions.trim() : '') ||
      leadIdx > 0 ||
      pendingUserAttachment ||
      strippedCallerSystemText ||
      agyCliAutoStripped
    ) {
      scopesTouched.add('system')
    }
    if (finalStaticSystemText) out.instructions = finalStaticSystemText
    else delete out.instructions

    if (typeof slicedInput === 'string') {
      firstUserSample = slicedInput.slice(0, 2000)
      const cleanedStr = cleanTurnUserString(slicedInput, {
        isFirstUserNoSystem: !finalStaticSystemText && !hadInboundSystem,
        mode,
        preset,
        appliedRules,
        scopesTouched,
        escapeSlashes,
        replacementRules: compiledReplacementRules,
      })
      if (pendingUserAttachment) {
        const attached = appendAttachmentToFirstUser('openai-responses', cleanedStr, pendingUserAttachment)
        out.input = attached.value
        if (attached.changed) {
          systemRelocatedToUser = true
          scopesTouched.add('contents_envelope')
        }
      } else {
        out.input = cleanedStr
      }
    } else if (Array.isArray(slicedInput)) {
      const foldedItems = []
      let pendingReminders = []
      const mergeRespReminder = (item, reminders, prepend) => {
        const remBlocks = reminders.map((r) => ({ type: 'input_text', text: r }))
        if (typeof item.content === 'string') {
          const joined = reminders.join('\n\n')
          return {
            ...item,
            content: item.content
              ? prepend
                ? `${joined}\n\n${item.content}`
                : `${item.content}\n\n${joined}`
              : joined,
          }
        }
        if (Array.isArray(item.content)) {
          return { ...item, content: prepend ? [...remBlocks, ...item.content] : [...item.content, ...remBlocks] }
        }
        return { ...item, content: remBlocks }
      }

      for (let i = 0; i < slicedInput.length; i += 1) {
        const it = slicedInput[i]
        if (!isPlainObj(it)) {
          foldedItems.push(it)
          continue
        }
        const role = typeof it.role === 'string' ? it.role.toLowerCase() : ''
        if (role === 'system' || role === 'developer') {
          if (effectivePlacement === 'strip' || agyCliAutoStripped) {
            systemStripped = true
            scopesTouched.add('system')
            appliedRules.add(agyCliAutoStripped ? 'inbound_system_agy_cli_strip' : 'inbound_system_strict_pure')
            continue
          }
          const wrapped = wrapMidTurnSystemReminder(extractTextFromGenericContent(it.content), {
            mode,
            appliedRules,
            replacementRules: compiledReplacementRules,
          })
          if (wrapped) {
            midTurnRemindersFolded += 1
            scopesTouched.add('contents_envelope')
            pendingReminders.push(wrapped)
          }
          continue
        }
        if (role === 'user' && pendingReminders.length) {
          foldedItems.push(mergeRespReminder(it, pendingReminders, true))
          pendingReminders = []
          continue
        }
        if (pendingReminders.length) {
          const prev = foldedItems[foldedItems.length - 1]
          if (isPlainObj(prev) && prev.role === 'user') {
            foldedItems[foldedItems.length - 1] = mergeRespReminder(prev, pendingReminders, false)
          } else {
            foldedItems.push({
              type: 'message',
              role: 'user',
              content: pendingReminders.map((r) => ({ type: 'input_text', text: r })),
            })
          }
          pendingReminders = []
        }
        foldedItems.push(it)
      }
      if (pendingReminders.length) {
        const prev = foldedItems[foldedItems.length - 1]
        if (isPlainObj(prev) && prev.role === 'user') {
          foldedItems[foldedItems.length - 1] = mergeRespReminder(prev, pendingReminders, false)
        } else {
          foldedItems.push({
            type: 'message',
            role: 'user',
            content: pendingReminders.map((r) => ({ type: 'input_text', text: r })),
          })
        }
        pendingReminders = []
      }

      const isRespCallType = (t) =>
        t === 'function_call' ||
        t === 'custom_tool_call' ||
        t === 'local_shell_call' ||
        t === 'shell_call' ||
        t === 'apply_patch_call' ||
        t === 'computer_call' ||
        t === 'tool_search_call'
      const isRespOutputType = (t) =>
        t === 'function_call_output' ||
        t === 'custom_tool_call_output' ||
        t === 'local_shell_call_output' ||
        t === 'shell_call_output' ||
        t === 'apply_patch_call_output' ||
        t === 'computer_call_output' ||
        t === 'tool_search_output'

      const hasLaterNonOutput = new Array(foldedItems.length).fill(false)
      let seenNonOutputFromRight = false
      for (let i = foldedItems.length - 1; i >= 0; i -= 1) {
        hasLaterNonOutput[i] = seenNonOutputFromRight
        const t = foldedItems[i]?.type
        if (t !== 'configuration_update' && !isRespOutputType(t)) seenNonOutputFromRight = true
      }

      const tracker = createWireToolCallTracker()
      const mappedItems = new Array(foldedItems.length)
      let inCallBatch = false
      let seenFirstUser = false
      for (let itemIdx = 0; itemIdx < foldedItems.length; itemIdx += 1) {
        const it = foldedItems[itemIdx]
        if (!isPlainObj(it)) {
          mappedItems[itemIdx] = it
          continue
        }
        if (it.type === 'input_file') {
          inCallBatch = false
          const isFirstUserNoSystem = !seenFirstUser && !finalStaticSystemText && !hadInboundSystem
          const decodedTop = decodeInlineTextDataUri(
            it.file_data || it.file_url,
            it.media_type || it.mime_type,
            it.filename,
          )
          if (decodedTop !== null) {
            seenFirstUser = true
            const cleanedTop = cleanTurnUserString(decodedTop || '.', {
              isFirstUserNoSystem,
              mode,
              preset,
              appliedRules,
              scopesTouched,
              escapeSlashes,
              replacementRules: compiledReplacementRules,
            })
            if (!firstUserSample) firstUserSample = cleanedTop.slice(0, 2000)
            mappedItems[itemIdx] = {
              type: 'message',
              role: 'user',
              content: [{ type: 'input_text', text: cleanedTop }],
            }
            continue
          }
        }
        const role = typeof it.role === 'string' ? it.role.toLowerCase() : ''
        const isUser =
          role === 'user' || (!role && !it.type && (typeof it.content === 'string' || Array.isArray(it.content)))
        const isFirstUserNoSystem = isUser && !seenFirstUser && !finalStaticSystemText && !hadInboundSystem
        if (isUser) {
          seenFirstUser = true
          if (!firstUserSample) firstUserSample = extractTextFromGenericContent(it.content).slice(0, 2000)
        }
        const formatTurnText = (rawStr) =>
          isUser
            ? cleanTurnUserString(rawStr, {
                isFirstUserNoSystem,
                mode,
                preset,
                appliedRules,
                scopesTouched,
                escapeSlashes,
                replacementRules: compiledReplacementRules,
              })
            : applyAllText(rawStr)

        let nextItem = it
        if (typeof nextItem.content === 'string') {
          const nextText = formatTurnText(nextItem.content)
          if (nextText !== nextItem.content) nextItem = { ...nextItem, content: nextText }
        } else if (Array.isArray(nextItem.content)) {
          let cChanged = false
          let nextContent = nextItem.content.map((part) => {
            if (isPlainObj(part) && part.type === 'input_file') {
              const decoded = decodeInlineTextDataUri(
                part.file_data || part.file_url,
                part.media_type || part.mime_type,
                part.filename,
                { extraDecodableTextMimes },
              )
              if (decoded !== null) {
                cChanged = true
                return { type: 'input_text', text: formatTurnText(decoded || '.') }
              }
            }
            if (isPlainObj(part) && typeof part.text === 'string') {
              const nextText = formatTurnText(part.text)
              if (nextText !== part.text) {
                cChanged = true
                return { ...part, text: nextText }
              }
            }
            return part
          })
          if (isUser) {
            const hasMedia = nextContent.some(
              (p) => isPlainObj(p) && (p.type === 'input_image' || p.type === 'image_url' || p.type === 'input_file'),
            )
            const hasNonEmptyText = nextContent.some(
              (p) =>
                isPlainObj(p) &&
                (p.type === 'input_text' || p.type === 'text') &&
                typeof p.text === 'string' &&
                p.text.trim(),
            )
            if (hasMedia && !hasNonEmptyText) {
              cChanged = true
              nextContent = nextContent.filter(
                (p) =>
                  !(isPlainObj(p) && (p.type === 'input_text' || p.type === 'text') && !String(p.text || '').trim()),
              )
              nextContent.push({ type: 'input_text', text: '.' })
            }
          }
          if (cChanged) nextItem = { ...nextItem, content: nextContent }
        }

        if (nextItem.type === 'reasoning' && nextItem.summary != null) {
          const cleanSum = sanitizeJsonControlCharsDeep(nextItem.summary)
          if (cleanSum !== nextItem.summary) nextItem = { ...nextItem, summary: cleanSum }
        }

        if (isRespCallType(nextItem.type)) {
          if (!inCallBatch) {
            tracker.startNewAssistantBatch()
            inCallBatch = true
          }
          const rawCallId =
            typeof nextItem.call_id === 'string' && nextItem.call_id.trim()
              ? nextItem.call_id.trim()
              : typeof nextItem.id === 'string' && nextItem.id.trim()
                ? nextItem.id.trim()
                : ''
          const autoId = !rawCallId
          if (rawCallId && !nextItem.call_id) {
            nextItem = { ...nextItem, call_id: rawCallId }
          }
          if (nextItem.type === 'function_call' && typeof nextItem.name === 'string') {
            const schema = toolSchemasByName.get(responsesToolIdentity(nextItem.name, nextItem.namespace))
            const nextArgs = rewriteSerializedToolArgs(nextItem.arguments, schema)
            if (nextArgs !== nextItem.arguments) nextItem = { ...nextItem, arguments: nextArgs }
          }
          const builtinName =
            nextItem.type === 'local_shell_call'
              ? 'local_shell'
              : nextItem.type === 'shell_call'
                ? 'shell'
                : nextItem.type === 'apply_patch_call'
                  ? 'apply_patch'
                  : nextItem.type === 'computer_call'
                    ? 'computer'
                    : nextItem.type === 'tool_search_call'
                      ? 'tool_search'
                      : nextItem.name || ''
          const hostIdx = itemIdx
          mappedItems[itemIdx] = nextItem
          tracker.registerCall({
            id: rawCallId,
            name: builtinName,
            autoId,
            adoptId(adopted) {
              const host = mappedItems[hostIdx]
              if (isPlainObj(host)) mappedItems[hostIdx] = { ...host, call_id: adopted }
            },
          })
          continue
        }

        if (isRespOutputType(nextItem.type)) {
          inCallBatch = false
          let extractedOutText = ''
          const preservedMediaParts = []
          if (typeof nextItem.output === 'string') {
            const cleanOut = applyAllText(nextItem.output)
            extractedOutText = cleanOut
            const finalOut = cleanOut.trim() ? cleanOut : 'Command executed successfully.'
            if (finalOut !== nextItem.output) nextItem = { ...nextItem, output: finalOut }
          } else if (Array.isArray(nextItem.output)) {
            let outArrChanged = false
            const textPieces = []
            const nextOutArr = nextItem.output.map((sub) => {
              if (isPlainObj(sub) && sub.type === 'input_file') {
                const dec = decodeInlineTextDataUri(
                  sub.file_data || sub.file_url,
                  sub.media_type || sub.mime_type,
                  sub.filename,
                )
                if (dec !== null) {
                  outArrChanged = true
                  const cleanDec = applyAllText(dec) || '.'
                  textPieces.push(cleanDec)
                  return { type: 'input_text', text: cleanDec }
                }
                preservedMediaParts.push(sub)
              } else if (isPlainObj(sub) && (sub.type === 'input_image' || sub.type === 'image_url')) {
                preservedMediaParts.push(sub)
              } else if (isPlainObj(sub) && typeof sub.text === 'string') {
                const cleanSub = applyAllText(sub.text)
                textPieces.push(cleanSub)
                if (cleanSub !== sub.text) {
                  outArrChanged = true
                  return { ...sub, text: cleanSub }
                }
              }
              return sub
            })
            extractedOutText = textPieces.join('\n')
            if (outArrChanged) nextItem = { ...nextItem, output: nextOutArr }
          } else if (isPlainObj(nextItem.output)) {
            let cleanObj = sanitizeJsonControlCharsDeep(nextItem.output)
            if (compiledReplacementRules) {
              const replacedObj = applyCragGeminiReplacementRulesDeep(cleanObj, compiledReplacementRules, {
                appliedRules,
              })
              if (replacedObj !== cleanObj) {
                scopesTouched.add('contents_replacement')
                cleanObj = replacedObj
              }
            }
            if (cleanObj !== nextItem.output) nextItem = { ...nextItem, output: cleanObj }
            extractedOutText = JSON.stringify(cleanObj)
          }

          const rawOutId =
            typeof nextItem.call_id === 'string' && nextItem.call_id.trim()
              ? nextItem.call_id.trim()
              : typeof nextItem.id === 'string' && nextItem.id.trim()
                ? nextItem.id.trim()
                : ''
          const fallbackOutName =
            nextItem.type === 'local_shell_call_output'
              ? 'local_shell'
              : nextItem.type === 'shell_call_output'
                ? 'shell'
                : nextItem.type === 'apply_patch_call_output'
                  ? 'apply_patch'
                  : nextItem.type === 'computer_call_output'
                    ? 'computer'
                    : nextItem.type === 'tool_search_output'
                      ? 'tool_search'
                      : nextItem.name || ''
          const batchRespIds = []
          for (let k = itemIdx; k < foldedItems.length; k += 1) {
            const ki = foldedItems[k]
            if (!isPlainObj(ki) || !isRespOutputType(ki.type)) break
            const kid =
              typeof ki.call_id === 'string' && ki.call_id.trim()
                ? ki.call_id.trim()
                : typeof ki.id === 'string' && ki.id.trim()
                  ? ki.id.trim()
                  : ''
            if (kid) batchRespIds.push(kid)
          }
          const reservedExactIds = tracker.collectReservedIds(batchRespIds)
          const match = tracker.matchResult({ id: rawOutId, name: fallbackOutName, reservedExactIds })
          if (match) {
            if (match.canonicalId && match.canonicalId !== nextItem.call_id) {
              nextItem = { ...nextItem, call_id: match.canonicalId }
            }
            mappedItems[itemIdx] = nextItem
            continue
          }
          if (hasLaterNonOutput[itemIdx]) {
            const note = formatHistoricalOrphanToolNote(fallbackOutName || rawOutId, extractedOutText, false)
            mappedItems[itemIdx] = {
              type: 'message',
              role: 'user',
              content: [{ type: 'input_text', text: note }, ...preservedMediaParts],
            }
            continue
          }
          mappedItems[itemIdx] = nextItem
          continue
        }

        if (nextItem.type !== 'reasoning') inCallBatch = false
        mappedItems[itemIdx] = nextItem
      }
      if (pendingUserAttachment) {
        const attached = appendAttachmentToFirstUser('openai-responses', mappedItems, pendingUserAttachment)
        out.input = attached.value
        if (attached.changed) {
          systemRelocatedToUser = true
          scopesTouched.add('contents_envelope')
        }
      } else {
        out.input = mappedItems
      }
    } else if (pendingUserAttachment) {
      const attached = appendAttachmentToFirstUser('openai-responses', slicedInput, pendingUserAttachment)
      out.input = attached.value
      if (attached.changed) {
        systemRelocatedToUser = true
        scopesTouched.add('contents_envelope')
      }
    }
  } else if (protocol === 'gemini') {
    if (out.system_instruction !== undefined) {
      if (out.systemInstruction === undefined) out.systemInstruction = out.system_instruction
      delete out.system_instruction
    }
    const staticParts = []
    const topSys = extractSystemText(out.systemInstruction)
    if (topSys) staticParts.push(topSys)

    const rawContents = Array.isArray(out.contents) ? out.contents : []
    let leadIdx = 0
    while (leadIdx < rawContents.length) {
      const c = rawContents[leadIdx]
      const r = typeof c?.role === 'string' ? c.role.toLowerCase() : ''
      if (r !== 'system' && r !== 'developer') break
      if (effectivePlacement === 'system' && leadIdx + 1 >= rawContents.length && leadIdx === 0) break
      const txt = Array.isArray(c.parts)
        ? c.parts
            .map((p) => (isPlainObj(p) && typeof p.text === 'string' ? p.text : ''))
            .filter(Boolean)
            .join('\n')
        : ''
      if (txt.trim()) staticParts.push(txt)
      leadIdx += 1
    }

    const joinedStatic = staticParts.join('\n\n')
    const resolvedSys = resolveStaticSystem(joinedStatic)
    finalStaticSystemText = resolvedSys.finalStaticSystemText
    relocatedCallerSystemText = resolvedSys.relocatedCallerText
    strippedCallerSystemText = resolvedSys.strippedCallerText
    if (strippedCallerSystemText || agyCliAutoStripped) systemStripped = true
    const pendingUserAttachment = resolvedSys.attachmentText
    if (
      finalStaticSystemText !== topSys ||
      leadIdx > 0 ||
      pendingUserAttachment ||
      strippedCallerSystemText ||
      agyCliAutoStripped
    ) {
      scopesTouched.add('system')
    }
    if (finalStaticSystemText) out.systemInstruction = { parts: [{ text: finalStaticSystemText }] }
    else delete out.systemInstruction

    const slicedContents = rawContents.slice(leadIdx)
    const foldedContents = []
    let pendingReminders = []
    for (let i = 0; i < slicedContents.length; i += 1) {
      const c = slicedContents[i]
      if (!isPlainObj(c)) {
        foldedContents.push(c)
        continue
      }
      const role = typeof c.role === 'string' ? c.role.toLowerCase() : ''
      if (role === 'system' || role === 'developer') {
        if (effectivePlacement === 'strip' || agyCliAutoStripped) {
          systemStripped = true
          scopesTouched.add('system')
          appliedRules.add(agyCliAutoStripped ? 'inbound_system_agy_cli_strip' : 'inbound_system_strict_pure')
          continue
        }
        const txt = Array.isArray(c.parts)
          ? c.parts
              .map((p) => (isPlainObj(p) && typeof p.text === 'string' ? p.text : ''))
              .filter(Boolean)
              .join('\n')
          : ''
        const wrapped = wrapMidTurnSystemReminder(txt, {
          mode,
          appliedRules,
          replacementRules: compiledReplacementRules,
        })
        if (wrapped) {
          midTurnRemindersFolded += 1
          scopesTouched.add('contents_envelope')
          pendingReminders.push(wrapped)
        }
        continue
      }
      const isUser = !role || role === 'user'
      if (isUser && pendingReminders.length) {
        const remParts = pendingReminders.map((r) => ({ text: r }))
        foldedContents.push({
          ...c,
          role: 'user',
          parts: [...remParts, ...(Array.isArray(c.parts) ? c.parts : [])],
        })
        pendingReminders = []
        continue
      }
      if (pendingReminders.length) {
        const remParts = pendingReminders.map((r) => ({ text: r }))
        const prev = foldedContents[foldedContents.length - 1]
        if (isPlainObj(prev) && (!prev.role || prev.role === 'user')) {
          foldedContents[foldedContents.length - 1] = {
            ...prev,
            role: 'user',
            parts: [...(Array.isArray(prev.parts) ? prev.parts : []), ...remParts],
          }
        } else {
          foldedContents.push({ role: 'user', parts: remParts })
        }
        pendingReminders = []
      }
      foldedContents.push(c)
    }
    if (pendingReminders.length) {
      const remParts = pendingReminders.map((r) => ({ text: r }))
      const prev = foldedContents[foldedContents.length - 1]
      if (isPlainObj(prev) && (!prev.role || prev.role === 'user')) {
        foldedContents[foldedContents.length - 1] = {
          ...prev,
          role: 'user',
          parts: [...(Array.isArray(prev.parts) ? prev.parts : []), ...remParts],
        }
      } else {
        foldedContents.push({ role: 'user', parts: remParts })
      }
      pendingReminders = []
    }

    const tracker = createWireToolCallTracker()
    const mappedContents = new Array(foldedContents.length)
    let seenFirstUser = false
    for (let turnIdx = 0; turnIdx < foldedContents.length; turnIdx += 1) {
      const c = foldedContents[turnIdx]
      if (!isPlainObj(c) || !Array.isArray(c.parts)) {
        mappedContents[turnIdx] = c
        continue
      }
      const roleLower = typeof c.role === 'string' ? c.role.toLowerCase() : ''
      const isModel = roleLower === 'model' || roleLower === 'assistant'
      const isUser = !isModel
      const isHistoricalTurn = turnIdx < foldedContents.length - 1
      if (isModel) tracker.startNewAssistantBatch()
      const isFirstUserNoSystem = isUser && !seenFirstUser && !finalStaticSystemText && !hadInboundSystem
      if (isUser) {
        seenFirstUser = true
        if (!firstUserSample) {
          firstUserSample = c.parts
            .map((p) => (isPlainObj(p) && typeof p.text === 'string' ? p.text : ''))
            .filter(Boolean)
            .join('\n')
            .slice(0, 2000)
        }
      }
      const formatTurnText = (rawStr) =>
        isUser
          ? cleanTurnUserString(rawStr, {
              isFirstUserNoSystem,
              mode,
              preset,
              appliedRules,
              scopesTouched,
              escapeSlashes,
              replacementRules: compiledReplacementRules,
            })
          : applyAllText(rawStr)

      const reservedExactIds = isUser
        ? tracker.collectReservedIds(
            c.parts.map((part) => {
              if (!isPlainObj(part)) return ''
              const fr = isPlainObj(part.functionResponse)
                ? part.functionResponse
                : isPlainObj(part.function_response)
                  ? part.function_response
                  : null
              return fr?.id
            }),
          )
        : null
      let turnChanged = false
      const nextParts = []
      for (const p of c.parts) {
        if (!isPlainObj(p)) {
          nextParts.push(p)
          continue
        }
        const rawInline = isPlainObj(p.inlineData) ? p.inlineData : isPlainObj(p.inline_data) ? p.inline_data : null
        if (rawInline) {
          const mime = rawInline.mimeType ?? rawInline.mime_type ?? ''
          const b64 = rawInline.data
          if (typeof b64 === 'string' && isInlinePlainTextMime(mime, { extraDecodableTextMimes })) {
            const dec = decodeInlinePlainTextBase64(b64, mime, { extraDecodableTextMimes })
            if (dec.ok) {
              turnChanged = true
              nextParts.push({ text: formatTurnText(dec.text || '.') })
              continue
            }
          }
        }
        if (typeof p.text === 'string') {
          const nextText = p.thought === true ? stripIllegalControlChars(p.text) : formatTurnText(p.text)
          if (nextText !== p.text) {
            turnChanged = true
            nextParts.push({ ...p, text: nextText })
            continue
          }
          nextParts.push(p)
          continue
        }
        const rawFc = isPlainObj(p.functionCall) ? p.functionCall : isPlainObj(p.function_call) ? p.function_call : null
        if (rawFc && typeof rawFc.name === 'string') {
          let nextFc = rawFc
          let fcChanged = p.function_call !== undefined
          const rawId = typeof rawFc.id === 'string' ? rawFc.id.trim() : ''
          const autoId = !rawId
          if (autoId && rawFc.id !== undefined) {
            nextFc = { ...nextFc }
            delete nextFc.id
            fcChanged = true
          }
          const schema = toolSchemasByName.get(rawFc.name)
          const nextArgs = rewriteSerializedToolArgs(rawFc.args, schema)
          if (nextArgs !== rawFc.args) {
            nextFc = { ...nextFc, args: nextArgs }
            fcChanged = true
          }
          let nextPart = p
          if (fcChanged) {
            turnChanged = true
            nextPart = { ...p, functionCall: nextFc }
            delete nextPart.function_call
          }
          const slotIdx = nextParts.length
          const hostTurnIdx = turnIdx
          nextParts.push(nextPart)
          tracker.registerCall({
            id: rawId,
            name: rawFc.name,
            autoId,
            adoptId(adopted) {
              const hostTurn = mappedContents[hostTurnIdx]
              if (hostTurn && Array.isArray(hostTurn.parts) && isPlainObj(hostTurn.parts[slotIdx]?.functionCall)) {
                const clonedParts = [...hostTurn.parts]
                clonedParts[slotIdx] = {
                  ...clonedParts[slotIdx],
                  functionCall: { ...clonedParts[slotIdx].functionCall, id: adopted },
                }
                mappedContents[hostTurnIdx] = { ...hostTurn, parts: clonedParts }
              }
            },
          })
          continue
        }
        const rawFr = isPlainObj(p.functionResponse)
          ? p.functionResponse
          : isPlainObj(p.function_response)
            ? p.function_response
            : null
        if (rawFr) {
          let nextFr = rawFr
          let frChanged = p.function_response !== undefined
          if (nextFr.response != null) {
            let cleanResp = sanitizeJsonControlCharsDeep(nextFr.response)
            if (cleanResp !== nextFr.response) {
              appliedRules.add('transport_control_chars')
              frChanged = true
            }
            if (compiledReplacementRules) {
              const replacedResp = applyCragGeminiReplacementRulesDeep(cleanResp, compiledReplacementRules, {
                appliedRules,
              })
              if (replacedResp !== cleanResp) {
                scopesTouched.add('contents_replacement')
                cleanResp = replacedResp
                frChanged = true
              }
            }
            if (cleanResp !== nextFr.response) {
              nextFr = { ...nextFr, response: cleanResp }
            }
          }
          const preservedNestedMedia = []
          if (Array.isArray(nextFr.parts)) {
            let nestedChanged = false
            const nextNested = nextFr.parts.map((np) => {
              if (!isPlainObj(np)) return np
              const nInline = isPlainObj(np.inlineData)
                ? np.inlineData
                : isPlainObj(np.inline_data)
                  ? np.inline_data
                  : null
              if (nInline) {
                const nMime = nInline.mimeType ?? nInline.mime_type ?? ''
                if (typeof nInline.data === 'string' && isInlinePlainTextMime(nMime, { extraDecodableTextMimes })) {
                  const dec = decodeInlinePlainTextBase64(nInline.data, undefined, { extraDecodableTextMimes })
                  if (dec.ok) {
                    nestedChanged = true
                    return { text: applyAllText(dec.text) || '.' }
                  }
                }
                preservedNestedMedia.push(np)
              } else if (isPlainObj(np.fileData) || isPlainObj(np.file_data)) {
                preservedNestedMedia.push(np)
              } else if (typeof np.text === 'string') {
                const cleanN = applyAllText(np.text)
                if (cleanN !== np.text) {
                  nestedChanged = true
                  return { ...np, text: cleanN }
                }
              }
              return np
            })
            if (nestedChanged) {
              nextFr = { ...nextFr, parts: nextNested }
              frChanged = true
            }
          }
          const rawFrId = typeof nextFr.id === 'string' ? nextFr.id.trim() : ''
          const rawFrName = typeof nextFr.name === 'string' ? nextFr.name.trim() : ''
          const match = tracker.matchResult({ id: rawFrId, name: rawFrName, reservedExactIds })
          if (match) {
            if (match.canonicalId && match.canonicalId !== nextFr.id) {
              nextFr = { ...nextFr, id: match.canonicalId }
              frChanged = true
            } else if (!match.canonicalId && !rawFrId && nextFr.id !== undefined) {
              nextFr = { ...nextFr }
              delete nextFr.id
              frChanged = true
            }
            if (frChanged) {
              turnChanged = true
              const nextPart = { ...p, functionResponse: nextFr }
              delete nextPart.function_response
              nextParts.push(nextPart)
            } else {
              nextParts.push(p)
            }
            continue
          }
          if (isHistoricalTurn) {
            turnChanged = true
            const respSummary =
              typeof nextFr.response === 'string' ? nextFr.response : JSON.stringify(nextFr.response ?? {})
            nextParts.push({
              text: formatHistoricalOrphanToolNote(rawFrName || rawFrId, respSummary, Boolean(nextFr.response?.error)),
            })
            for (const mediaPart of preservedNestedMedia) nextParts.push(mediaPart)
            continue
          }
          if (frChanged) {
            turnChanged = true
            const nextPart = { ...p, functionResponse: nextFr }
            delete nextPart.function_response
            nextParts.push(nextPart)
          } else {
            nextParts.push(p)
          }
          continue
        }
        nextParts.push(p)
      }
      if (isUser) {
        const hasMedia = nextParts.some(
          (p) =>
            isPlainObj(p) &&
            (p.inlineData != null || p.inline_data != null || p.fileData != null || p.file_data != null),
        )
        const hasFr = nextParts.some(
          (p) => isPlainObj(p) && (p.functionResponse != null || p.function_response != null),
        )
        const hasNonEmptyText = nextParts.some(
          (p) => isPlainObj(p) && p.thought !== true && typeof p.text === 'string' && p.text.trim(),
        )
        if (hasMedia && !hasFr && !hasNonEmptyText) {
          turnChanged = true
          const filtered = nextParts.filter(
            (p) => !(isPlainObj(p) && p.thought !== true && typeof p.text === 'string' && !p.text.trim()),
          )
          filtered.push({ text: '.' })
          mappedContents[turnIdx] = { ...c, parts: filtered }
          continue
        }
      }
      mappedContents[turnIdx] = turnChanged ? { ...c, parts: nextParts } : c
    }
    if (pendingUserAttachment) {
      const attached = appendAttachmentToFirstUser('gemini', mappedContents, pendingUserAttachment)
      out.contents = attached.value
      if (attached.changed) {
        systemRelocatedToUser = true
        scopesTouched.add('contents_envelope')
      }
    } else {
      out.contents = mappedContents
    }
  }

  // 5. Strip client session/internal control keys, cosmetic keys, and `observe_strip_7d` unknown keys
  for (const key of Object.keys(out)) {
    if (STRIPPED_CLIENT_CONTROL_KEYS.has(key) || STRIPPED_COSMETIC_KEYS.has(key)) {
      if (key !== 'system_prompt_mode') strippedFields.add(key)
      delete out[key]
      continue
    }
    if (observeUnknownFields && !effectiveAllowedBodyKeys.has(key)) {
      unknownTopFieldsObserved.add(key)
      delete out[key]
    }
  }

  // 6. Capability-gated `system_prompt_mode` (`0.5.7` requires it; `0.5.8+` `acp_admission_v1` forbids/deprecates it)
  if (!targetSupportsAcpAdmission) {
    out.system_prompt_mode = preset
  }

  const effectiveSystemSample = [finalStaticSystemText, relocatedCallerSystemText, strippedCallerSystemText]
    .filter(Boolean)
    .join('\n\n')
    .slice(0, 4000)
  const cliFamily = detectCliFamily({
    headers,
    systemText: effectiveSystemSample,
    firstUserText: firstUserSample,
  })
  const systemSha256 = finalStaticSystemText
    ? crypto.createHash('sha256').update(finalStaticSystemText, 'utf8').digest('hex')
    : null

  const calibration = {
    system_sha256: systemSha256,
    inbound_system_placement: effectivePlacement,
    system_relocated_to_user: systemRelocatedToUser,
    system_stripped: systemStripped,
    mid_turn_reminder_folded: midTurnRemindersFolded,
    stripped_cache_control_count: cacheStats.count,
    stripped_fields: [...strippedFields],
    unknown_top_fields_observed: [...unknownTopFieldsObserved],
    host_tags_escaped: appliedRules.has('host_tag_deconflict'),
  }
  const report = {
    profile: 'craggemini',
    mode,
    preset,
    inbound_system_placement: effectivePlacement,
    system_relocated_to_user: systemRelocatedToUser,
    system_stripped: systemStripped,
    cli_family: cliFamily,
    changed: scopesTouched.size > 0 || strippedFields.size > 0 || unknownTopFieldsObserved.size > 0,
    rules_applied: [...appliedRules],
    scopes_touched: [...scopesTouched],
    system_sha256: systemSha256,
    mid_turn_reminder_folded: midTurnRemindersFolded,
    stripped_cache_control_count: cacheStats.count,
    stripped_fields: [...strippedFields],
    unknown_top_fields_observed: [...unknownTopFieldsObserved],
  }

  return { body: out, report, calibration, toolSchemasByName }
}
