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

export const CRAGGEMINI_PROMPT_NORMALIZATION_MODES = Object.freeze(['auto', 'strict', 'off'])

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
const ANSI_ESCAPE_RE = /\x1b(?:\[[0-9;?]*[ -/]*[@-~]|\][^\x07\x1b]*(?:\x07|\x1b\\))/g
const ILLEGAL_CONTROL_RE = /[^\P{Cc}\n\r\t]/gu
const LEADING_SLASH_TOKEN_RE = /(^|\p{White_Space})(\/+)/gu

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
  { mode = 'auto', preset = 'official_full', deconflictHostTags = false, appliedRules = new Set() } = {},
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
    if (deconflictHostTags && preset === 'official_full') {
      current = deconflictHostReservedTags(current, appliedRules)
    }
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
    current = escapeSlashes ? sanitizeNativeTuiText(current) : stripIllegalControlChars(current)
    if (!current.trim()) return text
  }
  return current
}

function normalizeContentsField(
  contents,
  { hasSystemInstruction, mode, appliedRules, scopesTouched, escapeSlashes = true },
) {
  if (!Array.isArray(contents) || !contents.length || mode === 'off') {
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
      if (!part || typeof part.text !== 'string' || part.thought === true) return part
      const nextText = normalizeContentPartText(part.text, {
        isFirstUserNoSystem,
        mode,
        appliedRules,
        scopesTouched,
        escapeSlashes,
      })
      if (nextText !== part.text) {
        turnChanged = true
        return { ...part, text: nextText }
      }
      return part
    })
    if (!turnChanged) return turn
    anyChanged = true
    return { ...turn, parts: nextParts }
  })
  return { value: anyChanged ? nextContents : contents, changed: anyChanged }
}

function normalizeToolsField(tools, { mode, appliedRules, scopesTouched }) {
  if (!Array.isArray(tools) || !tools.length || mode === 'off') {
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
      const nextDesc = normalizeSystemText(decl.description, {
        mode,
        deconflictHostTags: false,
        appliedRules,
      })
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
  const globalPrompt =
    typeof policy?.globalPrompt === 'string' ? stripIllegalControlChars(policy.globalPrompt).trim() : ''

  const out = { ...body }
  const systemOpts = {
    mode,
    preset,
    deconflictHostTags: preset === 'official_full' || omitSystemPromptMode === true,
    appliedRules,
  }

  let systemChanged = false
  if (globalPrompt) {
    const existing = extractSystemText(out.systemInstruction)
    const merged = prependGlobalPromptIdempotent(existing, globalPrompt, systemOpts)
    const normalizedMerged = normalizeSystemText(merged, systemOpts)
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
  if (systemChanged) scopesTouched.add('system')

  const hasSystemInstruction = out.systemInstruction != null
  const nextContents = normalizeContentsField(out.contents, {
    hasSystemInstruction,
    mode,
    appliedRules,
    scopesTouched,
    escapeSlashes,
  })
  if (nextContents.changed) out.contents = nextContents.value

  const nextTools = normalizeToolsField(out.tools, {
    mode,
    appliedRules,
    scopesTouched,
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

function agyBridgeClientAlias(param) {
  return `_client_${param}`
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
export function avoidAgyBridgeParamCollisions(schema) {
  if (!isPlainObj(schema)) return schema
  const out = { ...schema }
  if (!isPlainObj(out.properties)) return out
  const props = { ...out.properties }
  const renames = new Map()
  for (const key of Object.keys(props)) {
    if (AGY_BRIDGE_INJECTED_PARAMS.has(key)) {
      const alias = agyBridgeClientAlias(key)
      if (!Object.hasOwn(props, alias)) {
        renames.set(key, alias)
        props[alias] = props[key]
        delete props[key]
      }
    }
  }
  out.properties = props
  if (Array.isArray(out.required)) {
    out.required = orderedDistinctStringsLocal(
      out.required.map((n) => (typeof n === 'string' && renames.has(n) ? renames.get(n) : n)),
    )
  }
  return out
}

/** Align historical `functionCall.args` with the forwarded schema before antigravity (#1915). */
export function forwardAgyBridgeToolArgs(args, schema) {
  if (!isPlainObj(args)) return args
  let out = null
  for (const name of AGY_BRIDGE_INJECTED_PARAMS) {
    if (!clientDeclaredAgyBridgeParam(schema, name)) continue
    const alias = agyBridgeClientAlias(name)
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
    const alias = agyBridgeClientAlias(name)
    const hasAlias = Object.hasOwn(args, alias)
    const hasOrig = Object.hasOwn(args, name)
    const clientDeclared = clientDeclaredAgyBridgeParam(schema, name)
    if (hasAlias) {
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
  'conversation',
  'prompt_cache_key',
  'prompt_cache_retention',
  'metadata',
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

function wrapMidTurnSystemReminder(rawText, { mode, appliedRules }) {
  if (typeof rawText !== 'string' || !rawText) return ''
  const cleaned = normalizeSystemText(rawText, {
    mode,
    deconflictHostTags: false,
    appliedRules,
  }).trim()
  if (!cleaned) return ''
  if (/^<system-reminder\b[^>]*>[\s\S]*<\/system-reminder>$/i.test(cleaned)) {
    return cleaned
  }
  return `<system-reminder>\n${cleaned}\n</system-reminder>`
}

export const MAX_INLINE_TEXT_DECODE_BYTES = 2 * 1024 * 1024

const INLINE_TEXT_BASE64_RE = /^(?:[A-Za-z0-9+/_-]{4})*(?:[A-Za-z0-9+/_-]{2}(?:==)?|[A-Za-z0-9+/_-]{3}=?)?$/
const UTF8_FATAL_DECODER = new TextDecoder('utf-8', { fatal: true })

export function normalizeMediaMimeType(mimeType) {
  return String(mimeType || '')
    .trim()
    .toLowerCase()
    .split(';')[0]
    .trim()
}

export function isInlinePlainTextMime(mimeType, { extraDecodableTextMimes = null } = {}) {
  return isAcpDecodableTextMime(mimeType, { extraMimes: extraDecodableTextMimes })
}

/**
 * Strictly decode an inline base64 payload when `mimeType` is a plain-text MIME.
 * Enforces base64 grammar, pre-decode byte ceiling (anti-OOM), and fatal UTF-8 validation.
 */
export function decodeInlinePlainTextBase64(
  rawData,
  mimeType = '',
  { maxBytes = MAX_INLINE_TEXT_DECODE_BYTES, extraDecodableTextMimes = null } = {},
) {
  const mime = normalizeMediaMimeType(mimeType)
  if (!isInlinePlainTextMime(mime, { extraDecodableTextMimes })) return { ok: false, reason: 'unsupported_mime', mime }
  if (typeof rawData !== 'string') return { ok: false, reason: 'invalid_base64', mime }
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
  const paddingLen = clean.endsWith('==') ? 2 : clean.endsWith('=') ? 1 : 0
  const estimatedBytes = Math.floor((clean.length * 3) / 4) - paddingLen
  if (estimatedBytes > maxBytes) {
    return { ok: false, reason: 'too_large', mime, maxBytes, actualBytes: estimatedBytes }
  }
  const normalized = clean.includes('-') || clean.includes('_') ? clean.replace(/-/g, '+').replace(/_/g, '/') : clean
  let buf
  try {
    buf = Buffer.from(normalized, 'base64')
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

function decodeInlineTextDataUri(rawUrl, fallbackMime = '', { extraDecodableTextMimes = null } = {}) {
  if (typeof rawUrl !== 'string' || !rawUrl) return null
  const trimmed = rawUrl.trim()
  const m = /^data:([^,]*?)(;base64)?,([\s\S]*)$/i.exec(trimmed)
  if (m) {
    const mime = m[1] || fallbackMime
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
  if (isInlinePlainTextMime(fallbackMime, { extraDecodableTextMimes }) && !/^(?:https?|gs|file):/i.test(trimmed)) {
    const decoded = decodeInlinePlainTextBase64(trimmed, fallbackMime, { extraDecodableTextMimes })
    return decoded.ok ? decoded.text : null
  }
  return null
}

/**
 * Copy-on-write recursive sanitizer stripping ANSI escapes and illegal C0 control characters
 * from arbitrary JSON payloads (used on Gemini `functionResponse.response`).
 */
export function sanitizeJsonControlCharsDeep(value) {
  if (typeof value === 'string') return stripIllegalControlChars(value)
  if (Array.isArray(value)) {
    let changed = false
    const next = value.map((item) => {
      const cleaned = sanitizeJsonControlCharsDeep(item)
      if (cleaned !== item) changed = true
      return cleaned
    })
    return changed ? next : value
  }
  if (!isPlainObj(value)) return value
  let changed = false
  const next = {}
  for (const [k, v] of Object.entries(value)) {
    const cleaned = sanitizeJsonControlCharsDeep(v)
    if (cleaned !== v) changed = true
    next[k] = cleaned
  }
  return changed ? next : value
}

function cleanTurnUserString(
  text,
  { isFirstUserNoSystem, mode, preset = 'official_full', appliedRules, scopesTouched, escapeSlashes },
) {
  if (typeof text !== 'string' || !text) return text
  const hygened = stripIllegalControlChars(text)
  if (hygened !== text) appliedRules.add('transport_control_chars')
  let norm = normalizeContentPartText(hygened, {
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
  return escapeSlashes ? sanitizeNativeTuiText(norm) : stripIllegalControlChars(norm)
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

function normalizeClientToolsForAntigravity(body, { mode, appliedRules, scopesTouched }) {
  const toolSchemasByName = new Map()
  let out = body
  const cleanDescription = (desc) => {
    if (typeof desc !== 'string' || !desc) return desc
    const next = normalizeSystemText(desc, { mode, deconflictHostTags: false, appliedRules })
    if (next !== desc) scopesTouched.add('tools')
    return next
  }

  if (Array.isArray(out.tools) && out.tools.length) {
    let toolsChanged = false
    const nextTools = out.tools.map((entry) => {
      if (!isPlainObj(entry)) return entry
      // Gemini functionDeclarations
      if (Array.isArray(entry.functionDeclarations)) {
        let entryChanged = false
        const nextDecls = entry.functionDeclarations.map((decl) => {
          if (!isPlainObj(decl)) return decl
          let declChanged = false
          let nextDecl = decl
          const name = typeof decl.name === 'string' ? decl.name : ''
          const rawSchema = isPlainObj(decl.parameters)
            ? decl.parameters
            : isPlainObj(decl.parametersJsonSchema)
              ? decl.parametersJsonSchema
              : null
          if (name && rawSchema) toolSchemasByName.set(name, rawSchema)
          if (isPlainObj(decl.parameters)) {
            const safe = avoidAgyBridgeParamCollisions(decl.parameters)
            if (safe !== decl.parameters) {
              nextDecl = { ...nextDecl, parameters: safe }
              declChanged = true
            }
          }
          if (isPlainObj(decl.parametersJsonSchema)) {
            const safe = avoidAgyBridgeParamCollisions(decl.parametersJsonSchema)
            if (safe !== decl.parametersJsonSchema) {
              nextDecl = { ...nextDecl, parametersJsonSchema: safe }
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
          return { ...entry, functionDeclarations: nextDecls }
        }
        return entry
      }
      // OpenAI Chat `{ type: 'function', function: { name, description, parameters } }`
      if (entry.type === 'function' && isPlainObj(entry.function)) {
        const fn = entry.function
        const name = typeof fn.name === 'string' ? fn.name : ''
        if (name && isPlainObj(fn.parameters)) toolSchemasByName.set(name, fn.parameters)
        let fnChanged = false
        let nextFn = fn
        if (isPlainObj(fn.parameters)) {
          const safe = avoidAgyBridgeParamCollisions(fn.parameters)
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
          return { ...entry, function: nextFn }
        }
        return entry
      }
      // Anthropic `{ name, description, input_schema }` or OpenAI Responses `{ type: 'function', name, description, parameters }`
      const name = typeof entry.name === 'string' ? entry.name : ''
      let entryChanged = false
      let nextEntry = entry
      if (isPlainObj(entry.input_schema)) {
        if (name) toolSchemasByName.set(name, entry.input_schema)
        const safe = avoidAgyBridgeParamCollisions(entry.input_schema)
        if (safe !== entry.input_schema) {
          nextEntry = { ...nextEntry, input_schema: safe }
          entryChanged = true
        }
      }
      if (isPlainObj(entry.parameters)) {
        if (name) toolSchemasByName.set(name, entry.parameters)
        const safe = avoidAgyBridgeParamCollisions(entry.parameters)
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
      return nextEntry
    })
    if (toolsChanged) out = { ...out, tools: nextTools }
  }

  if (Array.isArray(out.functions) && out.functions.length) {
    let fnsChanged = false
    const nextFns = out.functions.map((fn) => {
      if (!isPlainObj(fn)) return fn
      const name = typeof fn.name === 'string' ? fn.name : ''
      if (name && isPlainObj(fn.parameters)) toolSchemasByName.set(name, fn.parameters)
      let fnChanged = false
      let nextFn = fn
      if (isPlainObj(fn.parameters)) {
        const safe = avoidAgyBridgeParamCollisions(fn.parameters)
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

  return { body: out, toolSchemasByName }
}

function rewriteSerializedToolArgs(rawArgs, schema) {
  if (!schema || !clientDeclaredAgyBridgeParam(schema, 'toolSummary')) return rawArgs
  if (isPlainObj(rawArgs)) return forwardAgyBridgeToolArgs(rawArgs, schema)
  if (typeof rawArgs === 'string' && rawArgs.trim()) {
    try {
      const parsed = JSON.parse(rawArgs)
      if (isPlainObj(parsed)) {
        const next = forwardAgyBridgeToolArgs(parsed, schema)
        if (next !== parsed) return JSON.stringify(next)
      }
    } catch {}
  }
  return rawArgs
}

/**
 * Unified, idempotent pre-dispatch canonicalizer for all 4 inbound wire formats
 * targeting CRAGGemini (`antigravity`), running BEFORE passthrough vs IR fallback branching.
 *
 * Guarantees:
 * - Splits `static_system` (globalPrompt + top-level/leading system/developer) vs `turn_user_delta`
 *   (mid-conversation system/developer folded into `<system-reminder>` on adjacent user turns
 *   without mutating earlier message prefixes or `system_sha256`).
 * - Strips C0/ANSI control chars, vendor billing headers (`cch=`/`cc_version=`), recursive `cache_control`,
 *   client session/internal control keys, and unknown top-level keys (`observe_strip_7d`).
 * - Applies 13 CLI/dual-use normalization rules + 8 host-reserved tag de-conflictions outside fenced code.
 * - Renames colliding client `toolSummary` root schema properties & historical tool call arguments to `_client_toolSummary`.
 * - Gates `system_prompt_mode` emission off `targetSupportsAcpAdmission` (`acp_admission_v1`).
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
  const globalPrompt =
    typeof policy?.globalPrompt === 'string' ? stripIllegalControlChars(policy.globalPrompt).trim() : ''

  const systemOpts = {
    mode,
    preset,
    deconflictHostTags: preset === 'official_full' || targetSupportsAcpAdmission === true,
    appliedRules,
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
  const toolNorm = normalizeClientToolsForAntigravity(out, { mode, appliedRules, scopesTouched })
  out = toolNorm.body
  const toolSchemasByName = toolNorm.toolSchemasByName

  // 4. Protocol-specific `static_system` vs `turn_user_delta` split & normalization
  let finalStaticSystemText = ''
  let firstUserSample = ''

  if (protocol === 'anthropic') {
    const staticParts = []
    const inlineMuts = []
    if (typeof out.system === 'string' && out.system.trim()) {
      staticParts.push(out.system)
    } else if (Array.isArray(out.system)) {
      for (const blk of out.system) {
        if (typeof blk === 'string' && blk.trim()) staticParts.push(blk)
        else if (isPlainObj(blk) && typeof blk.text === 'string' && blk.text.trim()) staticParts.push(blk.text)
      }
    }

    const rawMsgs = Array.isArray(out.messages) ? out.messages : []
    const normalizeInlineDirectiveBlock = (blk) => {
      if (!isPlainObj(blk)) return null
      if (blk.type === 'tool_addition') {
        const defKey = isPlainObj(blk.tool_definition) ? 'tool_definition' : isPlainObj(blk.tool) ? 'tool' : null
        const rawDef = defKey ? blk[defKey] : null
        if (!rawDef) return blk
        let nextDef = rawDef
        if (typeof rawDef.description === 'string' && rawDef.description && mode !== 'off') {
          const nextDesc = normalizeSystemText(rawDef.description, {
            mode,
            deconflictHostTags: false,
            appliedRules,
          })
          if (nextDesc !== rawDef.description) {
            scopesTouched.add('tools')
            nextDef = { ...nextDef, description: nextDesc }
          }
        }
        if (isPlainObj(rawDef.input_schema)) {
          const avoided = avoidAgyBridgeParamCollisions(rawDef.input_schema, 'antigravity')
          if (avoided !== rawDef.input_schema) {
            nextDef = { ...nextDef, input_schema: avoided }
          }
          if (typeof rawDef.name === 'string' && rawDef.name) {
            toolSchemasByName.set(rawDef.name, nextDef.input_schema)
          }
        }
        return nextDef === rawDef ? blk : { ...blk, [defKey]: nextDef }
      }
      if (blk.type === 'tool_removal' || blk.type === 'tool_reference' || blk.type === 'clear_at') {
        return blk
      }
      return null
    }
    const splitAnthropicSystemTurn = (m) => {
      const directives = []
      const texts = []
      if (Array.isArray(m?.content)) {
        for (const blk of m.content) {
          const dir = normalizeInlineDirectiveBlock(blk)
          if (dir) {
            directives.push(dir)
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
      if (!split.hasDirective && leadIdx + 1 >= rawMsgs.length && leadIdx === 0 && leadingDirectiveMsgs.length === 0) {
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

    const rawStatic = prependGlobalPromptIdempotent(staticParts.join('\n\n'), globalPrompt, systemOpts)
    finalStaticSystemText = rawStatic ? normalizeSystemText(rawStatic, systemOpts).trim() : ''
    if (finalStaticSystemText !== staticParts.join('\n\n').trim() || leadIdx > 0) scopesTouched.add('system')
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
          const wrapped = wrapMidTurnSystemReminder(split.texts.join('\n\n'), { mode, appliedRules })
          if (wrapped) {
            midTurnRemindersFolded += 1
            scopesTouched.add('contents_envelope')
            pendingReminders.push(wrapped)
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

    let seenFirstUser = false
    out.messages = foldedMsgs.map((m) => {
      if (!isPlainObj(m)) return m
      const isUser = m.role === 'user'
      const isFirstUserNoSystem = isUser && !seenFirstUser && !finalStaticSystemText
      if (isUser) {
        seenFirstUser = true
        if (!firstUserSample) firstUserSample = extractTextFromGenericContent(m.content).slice(0, 2000)
      }
      if (typeof m.content === 'string') {
        const nextText = isUser
          ? cleanTurnUserString(m.content, { isFirstUserNoSystem, mode, appliedRules, scopesTouched, escapeSlashes })
          : stripIllegalControlChars(m.content)
        return nextText === m.content ? m : { ...m, content: nextText }
      }
      if (Array.isArray(m.content)) {
        let contentChanged = false
        const nextContent = []
        for (const blk of m.content) {
          if (!isPlainObj(blk)) {
            nextContent.push(blk)
            continue
          }
          if (blk.type === 'document' && isPlainObj(blk.source)) {
            if (blk.source.type === 'text' && typeof blk.source.data === 'string') {
              contentChanged = true
              nextContent.push({
                type: 'text',
                text: isUser
                  ? cleanTurnUserString(blk.source.data, {
                      isFirstUserNoSystem,
                      mode,
                      appliedRules,
                      scopesTouched,
                      escapeSlashes,
                    })
                  : stripIllegalControlChars(blk.source.data),
              })
              continue
            }
            if (blk.source.type === 'base64' && typeof blk.source.data === 'string') {
              const decoded = decodeInlinePlainTextBase64(blk.source.data, blk.source.media_type, {
                extraDecodableTextMimes,
              })
              if (decoded.ok) {
                contentChanged = true
                nextContent.push({
                  type: 'text',
                  text: isUser
                    ? cleanTurnUserString(decoded.text, {
                        isFirstUserNoSystem,
                        mode,
                        appliedRules,
                        scopesTouched,
                        escapeSlashes,
                      })
                    : stripIllegalControlChars(decoded.text),
                })
                continue
              }
            }
            if (blk.source.type === 'content' && Array.isArray(blk.source.content)) {
              contentChanged = true
              for (const sub of blk.source.content) {
                if (isPlainObj(sub) && sub.type === 'text' && typeof sub.text === 'string') {
                  nextContent.push({
                    type: 'text',
                    text: isUser
                      ? cleanTurnUserString(sub.text, {
                          isFirstUserNoSystem,
                          mode,
                          appliedRules,
                          scopesTouched,
                          escapeSlashes,
                        })
                      : stripIllegalControlChars(sub.text),
                  })
                } else {
                  nextContent.push(sub)
                }
              }
              continue
            }
          }
          if (blk.type === 'text' && typeof blk.text === 'string') {
            const nextText = isUser
              ? cleanTurnUserString(blk.text, {
                  isFirstUserNoSystem,
                  mode,
                  appliedRules,
                  scopesTouched,
                  escapeSlashes,
                })
              : stripIllegalControlChars(blk.text)
            if (nextText !== blk.text) {
              contentChanged = true
              nextContent.push({ ...blk, text: nextText })
              continue
            }
          } else if (blk.type === 'tool_result') {
            if (typeof blk.content === 'string') {
              const cleanOut = stripIllegalControlChars(blk.content)
              if (cleanOut !== blk.content) {
                contentChanged = true
                nextContent.push({ ...blk, content: cleanOut })
                continue
              }
            } else if (Array.isArray(blk.content)) {
              let subChanged = false
              const nextSub = blk.content.map((sub) => {
                if (
                  isPlainObj(sub) &&
                  sub.type === 'document' &&
                  isPlainObj(sub.source) &&
                  sub.source.type === 'base64' &&
                  typeof sub.source.data === 'string'
                ) {
                  const decoded = decodeInlinePlainTextBase64(sub.source.data, sub.source.media_type, {
                    extraDecodableTextMimes,
                  })
                  if (decoded.ok) {
                    subChanged = true
                    return { type: 'text', text: stripIllegalControlChars(decoded.text) }
                  }
                }
                if (isPlainObj(sub) && typeof sub.text === 'string') {
                  const cleanSub = stripIllegalControlChars(sub.text)
                  if (cleanSub !== sub.text) {
                    subChanged = true
                    return { ...sub, text: cleanSub }
                  }
                }
                return sub
              })
              if (subChanged) {
                contentChanged = true
                nextContent.push({ ...blk, content: nextSub })
                continue
              }
            }
          } else if (blk.type === 'tool_use' && typeof blk.name === 'string' && isPlainObj(blk.input)) {
            const schema = toolSchemasByName.get(blk.name)
            const nextInput = rewriteSerializedToolArgs(blk.input, schema)
            if (nextInput !== blk.input) {
              contentChanged = true
              nextContent.push({ ...blk, input: nextInput })
              continue
            }
          }
          nextContent.push(blk)
        }
        return contentChanged ? { ...m, content: nextContent } : m
      }
      return m
    })
  } else if (protocol === 'openai-chat') {
    const rawMsgs = Array.isArray(out.messages) ? out.messages : []
    const staticParts = []
    let leadIdx = 0
    while (leadIdx < rawMsgs.length) {
      const m = rawMsgs[leadIdx]
      const r = typeof m?.role === 'string' ? m.role.toLowerCase() : ''
      if (r !== 'system' && r !== 'developer') break
      if (leadIdx + 1 >= rawMsgs.length && leadIdx === 0) break
      const txt = extractTextFromGenericContent(m.content)
      if (txt.trim()) staticParts.push(txt)
      leadIdx += 1
    }

    const rawStatic = prependGlobalPromptIdempotent(staticParts.join('\n\n'), globalPrompt, systemOpts)
    finalStaticSystemText = rawStatic ? normalizeSystemText(rawStatic, systemOpts).trim() : ''
    if (finalStaticSystemText !== staticParts.join('\n\n').trim()) scopesTouched.add('system')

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
        const wrapped = wrapMidTurnSystemReminder(extractTextFromGenericContent(m.content), { mode, appliedRules })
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

    let seenFirstUser = false
    const cleanedTurns = foldedMsgs.map((m) => {
      if (!isPlainObj(m)) return m
      const role = typeof m.role === 'string' ? m.role.toLowerCase() : ''
      const isUser = role === 'user'
      const isFirstUserNoSystem = isUser && !seenFirstUser && !finalStaticSystemText
      if (isUser) {
        seenFirstUser = true
        if (!firstUserSample) firstUserSample = extractTextFromGenericContent(m.content).slice(0, 2000)
      }
      let nextMsg = m
      if (typeof m.content === 'string') {
        const nextText = isUser
          ? cleanTurnUserString(m.content, { isFirstUserNoSystem, mode, appliedRules, scopesTouched, escapeSlashes })
          : stripIllegalControlChars(m.content)
        if (nextText !== m.content) nextMsg = { ...nextMsg, content: nextText }
      } else if (Array.isArray(m.content)) {
        let cChanged = false
        const nextContent = m.content.map((part) => {
          if (isPlainObj(part) && part.type === 'file' && isPlainObj(part.file)) {
            const decoded = decodeInlineTextDataUri(part.file.file_data || part.file.data, part.file.media_type, {
              extraDecodableTextMimes,
            })
            if (decoded !== null) {
              cChanged = true
              return {
                type: 'text',
                text: isUser
                  ? cleanTurnUserString(decoded, {
                      isFirstUserNoSystem,
                      mode,
                      appliedRules,
                      scopesTouched,
                      escapeSlashes,
                    })
                  : stripIllegalControlChars(decoded),
              }
            }
          }
          if (isPlainObj(part) && typeof part.text === 'string') {
            const nextText = isUser
              ? cleanTurnUserString(part.text, {
                  isFirstUserNoSystem,
                  mode,
                  appliedRules,
                  scopesTouched,
                  escapeSlashes,
                })
              : stripIllegalControlChars(part.text)
            if (nextText !== part.text) {
              cChanged = true
              return { ...part, text: nextText }
            }
          }
          return part
        })
        if (cChanged) nextMsg = { ...nextMsg, content: nextContent }
      }
      if (Array.isArray(nextMsg.tool_calls)) {
        let tcChanged = false
        const nextTcs = nextMsg.tool_calls.map((tc) => {
          if (isPlainObj(tc) && isPlainObj(tc.function) && typeof tc.function.name === 'string') {
            const schema = toolSchemasByName.get(tc.function.name)
            const nextArgs = rewriteSerializedToolArgs(tc.function.arguments, schema)
            if (nextArgs !== tc.function.arguments) {
              tcChanged = true
              return { ...tc, function: { ...tc.function, arguments: nextArgs } }
            }
          }
          return tc
        })
        if (tcChanged) nextMsg = { ...nextMsg, tool_calls: nextTcs }
      }
      if (isPlainObj(nextMsg.function_call) && typeof nextMsg.function_call.name === 'string') {
        const schema = toolSchemasByName.get(nextMsg.function_call.name)
        const nextArgs = rewriteSerializedToolArgs(nextMsg.function_call.arguments, schema)
        if (nextArgs !== nextMsg.function_call.arguments) {
          nextMsg = { ...nextMsg, function_call: { ...nextMsg.function_call, arguments: nextArgs } }
        }
      }
      return nextMsg
    })

    out.messages = finalStaticSystemText
      ? [{ role: 'system', content: finalStaticSystemText }, ...cleanedTurns]
      : cleanedTurns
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
        if (leadIdx + 1 >= items.length && leadIdx === 0) break
        const txt = extractTextFromGenericContent(it.content)
        if (txt.trim()) staticParts.push(txt)
        leadIdx += 1
      }
      slicedInput = items.slice(leadIdx)
    }

    const rawStatic = prependGlobalPromptIdempotent(staticParts.join('\n\n'), globalPrompt, systemOpts)
    finalStaticSystemText = rawStatic ? normalizeSystemText(rawStatic, systemOpts).trim() : ''
    if (
      finalStaticSystemText !== (typeof out.instructions === 'string' ? out.instructions.trim() : '') ||
      leadIdx > 0
    ) {
      scopesTouched.add('system')
    }
    if (finalStaticSystemText) out.instructions = finalStaticSystemText
    else delete out.instructions

    if (typeof slicedInput === 'string') {
      firstUserSample = slicedInput.slice(0, 2000)
      out.input = cleanTurnUserString(slicedInput, {
        isFirstUserNoSystem: !finalStaticSystemText,
        mode,
        appliedRules,
        scopesTouched,
        escapeSlashes,
      })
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
          const wrapped = wrapMidTurnSystemReminder(extractTextFromGenericContent(it.content), { mode, appliedRules })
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

      let seenFirstUser = false
      out.input = foldedItems.map((it) => {
        if (!isPlainObj(it)) return it
        const role = typeof it.role === 'string' ? it.role.toLowerCase() : ''
        const isUser =
          role === 'user' || (!role && !it.type && (typeof it.content === 'string' || Array.isArray(it.content)))
        const isFirstUserNoSystem = isUser && !seenFirstUser && !finalStaticSystemText
        if (isUser) {
          seenFirstUser = true
          if (!firstUserSample) firstUserSample = extractTextFromGenericContent(it.content).slice(0, 2000)
        }
        let nextItem = it
        if (typeof it.content === 'string') {
          const nextText = isUser
            ? cleanTurnUserString(it.content, { isFirstUserNoSystem, mode, appliedRules, scopesTouched, escapeSlashes })
            : stripIllegalControlChars(it.content)
          if (nextText !== it.content) nextItem = { ...nextItem, content: nextText }
        } else if (Array.isArray(it.content)) {
          let cChanged = false
          const nextContent = it.content.map((part) => {
            if (isPlainObj(part) && part.type === 'input_file') {
              const decoded = decodeInlineTextDataUri(part.file_data, part.media_type, { extraDecodableTextMimes })
              if (decoded !== null) {
                cChanged = true
                return {
                  type: 'input_text',
                  text: isUser
                    ? cleanTurnUserString(decoded, {
                        isFirstUserNoSystem,
                        mode,
                        appliedRules,
                        scopesTouched,
                        escapeSlashes,
                      })
                    : stripIllegalControlChars(decoded),
                }
              }
            }
            if (isPlainObj(part) && typeof part.text === 'string') {
              const nextText = isUser
                ? cleanTurnUserString(part.text, {
                    isFirstUserNoSystem,
                    mode,
                    appliedRules,
                    scopesTouched,
                    escapeSlashes,
                  })
                : stripIllegalControlChars(part.text)
              if (nextText !== part.text) {
                cChanged = true
                return { ...part, text: nextText }
              }
            }
            return part
          })
          if (cChanged) nextItem = { ...nextItem, content: nextContent }
        }
        if (typeof nextItem.output === 'string') {
          const cleanOut = stripIllegalControlChars(nextItem.output)
          if (cleanOut !== nextItem.output) nextItem = { ...nextItem, output: cleanOut }
        }
        if (nextItem.type === 'function_call' && typeof nextItem.name === 'string') {
          const schema = toolSchemasByName.get(nextItem.name)
          const nextArgs = rewriteSerializedToolArgs(nextItem.arguments, schema)
          if (nextArgs !== nextItem.arguments) nextItem = { ...nextItem, arguments: nextArgs }
        }
        return nextItem
      })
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
      if (leadIdx + 1 >= rawContents.length && leadIdx === 0) break
      const txt = Array.isArray(c.parts)
        ? c.parts
            .map((p) => (isPlainObj(p) && typeof p.text === 'string' ? p.text : ''))
            .filter(Boolean)
            .join('\n')
        : ''
      if (txt.trim()) staticParts.push(txt)
      leadIdx += 1
    }

    const rawStatic = prependGlobalPromptIdempotent(staticParts.join('\n\n'), globalPrompt, systemOpts)
    finalStaticSystemText = rawStatic ? normalizeSystemText(rawStatic, systemOpts).trim() : ''
    if (finalStaticSystemText !== topSys || leadIdx > 0) scopesTouched.add('system')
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
        const txt = Array.isArray(c.parts)
          ? c.parts
              .map((p) => (isPlainObj(p) && typeof p.text === 'string' ? p.text : ''))
              .filter(Boolean)
              .join('\n')
          : ''
        const wrapped = wrapMidTurnSystemReminder(txt, { mode, appliedRules })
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

    let seenFirstUser = false
    out.contents = foldedContents.map((c) => {
      if (!isPlainObj(c) || !Array.isArray(c.parts)) return c
      const isUser = !c.role || c.role === 'user'
      const isFirstUserNoSystem = isUser && !seenFirstUser && !finalStaticSystemText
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
      let turnChanged = false
      const nextParts = c.parts.map((p) => {
        if (!isPlainObj(p)) return p
        const inline = isPlainObj(p.inlineData) ? p.inlineData : isPlainObj(p.inline_data) ? p.inline_data : null
        if (inline) {
          const decoded = decodeInlinePlainTextBase64(inline.data, inline.mimeType ?? inline.mime_type, {
            extraDecodableTextMimes,
          })
          if (decoded.ok) {
            turnChanged = true
            return {
              text: isUser
                ? cleanTurnUserString(decoded.text, {
                    isFirstUserNoSystem,
                    mode,
                    appliedRules,
                    scopesTouched,
                    escapeSlashes,
                  })
                : stripIllegalControlChars(decoded.text),
            }
          }
          return p
        }
        if (typeof p.text === 'string' && p.thought !== true) {
          const nextText = isUser
            ? cleanTurnUserString(p.text, { isFirstUserNoSystem, mode, appliedRules, scopesTouched, escapeSlashes })
            : stripIllegalControlChars(p.text)
          if (nextText !== p.text) {
            turnChanged = true
            return { ...p, text: nextText }
          }
        } else if (isPlainObj(p.functionCall) && typeof p.functionCall.name === 'string') {
          const schema = toolSchemasByName.get(p.functionCall.name)
          const nextArgs = rewriteSerializedToolArgs(p.functionCall.args, schema)
          if (nextArgs !== p.functionCall.args) {
            turnChanged = true
            return { ...p, functionCall: { ...p.functionCall, args: nextArgs } }
          }
        } else if (isPlainObj(p.functionResponse) || isPlainObj(p.function_response)) {
          const frKey = isPlainObj(p.functionResponse) ? 'functionResponse' : 'function_response'
          const fr = p[frKey]
          let frChanged = false
          let nextFr = fr
          if (fr.response !== undefined) {
            const cleanResp = sanitizeJsonControlCharsDeep(fr.response)
            if (cleanResp !== fr.response) {
              frChanged = true
              appliedRules.add('transport_control_chars')
              nextFr = { ...nextFr, response: cleanResp }
            }
          }
          if (Array.isArray(fr.parts)) {
            let partsChanged = false
            const nextFrParts = fr.parts.map((sub) => {
              if (!isPlainObj(sub)) return sub
              const subInline = isPlainObj(sub.inlineData)
                ? sub.inlineData
                : isPlainObj(sub.inline_data)
                  ? sub.inline_data
                  : null
              if (subInline) {
                const decoded = decodeInlinePlainTextBase64(subInline.data, subInline.mimeType ?? subInline.mime_type, {
                  extraDecodableTextMimes,
                })
                if (decoded.ok) {
                  partsChanged = true
                  return { text: stripIllegalControlChars(decoded.text) }
                }
              }
              if (typeof sub.text === 'string' && sub.thought !== true) {
                const cleanSubText = stripIllegalControlChars(sub.text)
                if (cleanSubText !== sub.text) {
                  partsChanged = true
                  appliedRules.add('transport_control_chars')
                  return { ...sub, text: cleanSubText }
                }
              }
              return sub
            })
            if (partsChanged) {
              frChanged = true
              nextFr = { ...nextFr, parts: nextFrParts }
            }
          }
          if (frChanged) {
            turnChanged = true
            return { ...p, [frKey]: nextFr }
          }
        }
        return p
      })
      return turnChanged ? { ...c, parts: nextParts } : c
    })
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

  const cliFamily = detectCliFamily({
    headers,
    systemText: finalStaticSystemText.slice(0, 4000),
    firstUserText: firstUserSample,
  })
  const systemSha256 = finalStaticSystemText
    ? crypto.createHash('sha256').update(finalStaticSystemText, 'utf8').digest('hex')
    : null

  const calibration = {
    system_sha256: systemSha256,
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
