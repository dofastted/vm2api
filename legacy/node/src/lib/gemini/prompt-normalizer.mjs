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
import {
  applyCragGeminiInboundSystemPolicy,
  CRAGGEMINI_SYSTEM_PROMPT_TAG_DEFAULT,
  isAgyCliRequest,
  normalizeCragGeminiCustomAgentProfile,
  normalizeCragGeminiInboundSystemMode,
  normalizeCragGeminiSystemPlacement,
  normalizeCragGeminiSystemPromptTag,
  stripForeignTopLevelSystemKeys,
} from './inbound-system-policy.mjs'
import {
  canonicalizeInlineBase64,
  clampEffortToSupported,
  effortFromThinkingBudget,
  isDecodableInlineTextMime,
  isSupportedGeminiInlineBinaryMime,
  normalizeGeminiEffortToken,
  normalizeGeminiMediaMime,
  normalizeInboundEffortSignal,
  resolveGeminiModelFormatProfile,
  thinkingBudgetFromEffort,
} from '../protocol/gemini-model-policy.mjs'
import { normalizeAnthropicImageBlock, normalizeInlineImageDataUrl } from '../protocol/remote-image-materialize.mjs'
import {
  DEFAULT_GEMINI_WAF_SANITIZER_CONFIG,
  PART_SCOPE,
  PI_CODEMODE_SCAN_MAX_CHARS,
  applyWafCustomRulesToText,
  cleanToolOutputBillingValue,
  cleanWafHeaderText,
  collapseTextDataUrlsInValue,
  compileWafCustomRules,
  createCustomMatchTracker,
  deepCleanUndefined,
  dropBillingParts,
  extractAnchorRegions,
  extractTextDataUrls,
  finalizeCustomMatches,
  hasLeadingClientPersona,
  hasToolOutputBillingSuspect,
  isBillingMetadata,
  isHermesJsEngineContext,
  isProtectedThoughtPart,
  mergeGeminiWafSanitizerConfig,
  normalizeAnchoredRegions,
  normalizeGeminiWafSanitizerConfig,
  normalizeSemanticDirectives,
  normalizeStructuralClientPersona,
  normalizeTextIdentityWith,
  protectCodeBlocks,
  replaceCompetitorHarnessWithAntigravity,
  resolveEffectiveWafCtfPolicy,
  resolveEffectiveWafDataUrlMode,
  restoreCodeBlocks,
  sanitizeGeminiPayload,
  scrubCompetitorHarnessIdentity,
  scrubOpenClawHermesIdentity,
  stripPipelineMarkers,
  validateGeminiWafSanitizerPatch,
} from './waf-prompt-sanitizer.mjs'
import { getModelEntry } from '../protocol/model-policy.mjs'
import {
  buildSegmentRecord,
  computePolicyDigest,
  computeSegmentDigest,
  materializeCachedSegment,
  prepareSanitizerPrefix,
  replayCachedSegmentTelemetry,
} from '../protocol/sanitizer-prefix-cache.mjs'

export const CRAGGEMINI_PROMPT_NORMALIZATION_MODES = Object.freeze(['auto', 'strict', 'off'])
export const MAX_INLINE_TEXT_DECODE_BYTES = 2 * 1024 * 1024

const GOOGLE_ANTIGRAVITY_IDENTITY = 'You are a coding assistant powered by Google Gemini in Antigravity.'
const NEUTRALIZED_CODEX_LINE_RE =
  /\bYou are a coding agent running in a terminal(?:-based coding assistant\.| coding environment\b)/g
const NEUTRALIZED_CODEX_PLACEHOLDER_RE = /__VM2API_NEUTRAL_CODEX_(\d+)__/g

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
  /<(system-reminder|system_reminder|system|system_instruction|instructions|user_instructions|permissions\s+instructions|agent_instructions)(\b[^>]*)>([\s\S]*?)<\/\1>/gi
const SYSTEM_CONTEXT_BLOCK_RE = /\[System Context\]([\s\S]*?)\[\/System Context\]/g
const SYSTEM_REMINDER_PAIRED_RE = /<system-reminder\b[^>]*>([\s\S]*?)<\/system-reminder>/gi
const SYSTEM_REMINDER_PROSE_TAG_RE =
  /`?<system-reminder\b[^>]*>`?(?=[ \t]+(?:blocks?|messages?|tags?|envelopes?|sections?)\b)/gi
const SYSTEM_REMINDER_ORPHAN_TAG_RE = /`?<\/?system-reminder\b[^>]*>`?/gi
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
  skills: 'caller_skills',
  artifacts: 'caller_artifacts',
  guidelines: 'caller_guidelines',
  work_efficiently: 'caller_work_efficiently',
  communication_style: 'caller_communication_style',
  slash_commands: 'caller_slash_commands',
  messaging: 'caller_messaging',
  subagents: 'caller_subagents',
  terminal_sandbox: 'caller_terminal_sandbox',
  conversation_transcript: 'caller_conversation_transcript',
  mcp_servers: 'caller_mcp_servers',
  workflows: 'caller_workflows',
  cli_overrides: 'caller_cli_overrides',
})
const HOST_RESERVED_OPEN_CLOSE_RE =
  /<(\/?)(identity|USER_REQUEST|user_rules|user_information|ADDITIONAL_METADATA|antigravity|agy_internal|system_prompt_boundary|skills|artifacts|guidelines|work_efficiently|communication_style|slash_commands|messaging|subagents|terminal_sandbox|conversation_transcript|mcp_servers|workflows|cli_overrides)(\b[^>]*)>/gi

const DEFAULT_ATTACHED_SYSTEM_PROMPT_LIMIT_BYTES = 190_000

/**
 * Legacy wrapper tag emitted by CRAGGemini <= v2.0.195. NO LONGER emitted outbound: it is kept
 * ONLY as an inbound spoof-guard alias so a client literally injecting
 * `<attached_system_prompt>` (or a Turn-1 envelope left over from an older control plane) is still
 * detected, escaped, and de-duplicated instead of passing through to the upstream.
 */
const LEGACY_ATTACHED_SYSTEM_PROMPT_TAG = 'attached_system_prompt'

/**
 * Per-request wrapper-tag descriptor derived from
 * `routing.compatibility.craggemini_system_prompt_tag` (default `system_prompt`).
 *
 * `envelopeRe` / `tagRe` also match the legacy tag so inbound spoof protection and pass-2
 * idempotency keep working across a tag change, while every OUTBOUND wrapper uses `open`/`close`.
 */
function buildSystemPromptTagSpec(tag) {
  const safeTag = normalizeCragGeminiSystemPromptTag(tag)
  const alt =
    safeTag.toLowerCase() === LEGACY_ATTACHED_SYSTEM_PROMPT_TAG
      ? safeTag
      : `${safeTag}|${LEGACY_ATTACHED_SYSTEM_PROMPT_TAG}`
  return {
    tag: safeTag,
    open: `<${safeTag}>`,
    close: `</${safeTag}>`,
    /** Matches opening/closing wrapper tags (configured + legacy) for inner-tag escaping. */
    tagRe: new RegExp(`<(\\/?)(${alt})(\\b[^>]*)>`, 'gi'),
    /**
     * Matches a full wrapper envelope (configured + legacy) for cleaning/stripping. Written as
     * `(?:<a>..</a>|<b>..</b>)` rather than a backreference so open/close tags can never be
     * mismatched, and so the pattern stays portable to the Rust `regex` crate (no backrefs).
     */
    envelopeRe: new RegExp(
      safeTag.toLowerCase() === LEGACY_ATTACHED_SYSTEM_PROMPT_TAG
        ? `<(${safeTag})\\b[^>]*>([\\s\\S]*?)<\\/${safeTag}>`
        : `<(${safeTag})\\b[^>]*>([\\s\\S]*?)<\\/${safeTag}>` +
            `|<(${LEGACY_ATTACHED_SYSTEM_PROMPT_TAG})\\b[^>]*>([\\s\\S]*?)<\\/${LEGACY_ATTACHED_SYSTEM_PROMPT_TAG}>`,
      'gi',
    ),
    /** Lowercased prefixes used for cheap `includes` pre-checks. */
    openPrefixes:
      safeTag.toLowerCase() === LEGACY_ATTACHED_SYSTEM_PROMPT_TAG
        ? [`<${safeTag.toLowerCase()}`]
        : [`<${safeTag.toLowerCase()}`, `<${LEGACY_ATTACHED_SYSTEM_PROMPT_TAG}`],
  }
}

const DEFAULT_SYSTEM_PROMPT_TAG_SPEC = buildSystemPromptTagSpec(CRAGGEMINI_SYSTEM_PROMPT_TAG_DEFAULT)

function resolveSystemPromptTagSpec(spec) {
  if (spec && typeof spec === 'object' && typeof spec.open === 'string') return spec
  if (typeof spec === 'string' && spec.trim()) return buildSystemPromptTagSpec(spec)
  return DEFAULT_SYSTEM_PROMPT_TAG_SPEC
}

/** True when `text` mentions the configured or legacy wrapper tag at all (cheap pre-check). */
function mentionsSystemPromptTag(text, tagSpec) {
  if (typeof text !== 'string' || !text.includes('<')) return false
  const lower = text.toLowerCase()
  return resolveSystemPromptTagSpec(tagSpec).openPrefixes.some((p) => lower.includes(p))
}

const SECURITY_POLICY_ANCHOR_RE =
  /\b(?:dual-use|authorized\s+security|authorization\s+context|defensive\s+security|refuse\s+requests|malicious\s+purposes|pentest(?:ing)?|security\s+(?:testing|research|assessment))\b/i
const SECURITY_PAREN_RE = /[ \t]*\(([^)\n]{6,240})\)/g
const OFFENSIVE_CLUSTER_RE =
  /\b(?:C2\s+frameworks?|command[- ]and[- ]control|exploit\s+development|credential\s+(?:testing|harvesting|dumping|stuffing)|supply\s+chain\s+compromise|ransomware|malware|reverse\s+shells?|rootkits?|keyloggers?|botnets?|zero-day|0-day)\b/i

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

/**
 * Apply `transform(prose)` outside single-line Markdown inline-code spans (`` `...` ``),
 * preserving inline technical identifiers/commands verbatim while fenced code is already protected.
 */
function mapOutsideInlineCode(segment, transform) {
  if (typeof segment !== 'string' || !segment) return ''
  if (!segment.includes('`')) return transform(segment)
  const { text: protectedText, placeholders } = protectCodeBlocks(segment, { includeInline: true })
  const next = transform(protectedText)
  if (next === protectedText) return segment
  return restoreCodeBlocks(next, placeholders)
}

/**
 * Strip cross-vendor billing/attribution header lines (e.g. Anthropic `x-anthropic-billing-header:`,
 * `cc_version=`/`cch=`) strictly outside Markdown fenced code blocks.
 * Delegates to the WAF Header track (SSOT).
 */
export function stripVendorBillingLines(text) {
  if (typeof text !== 'string' || !text) return ''
  return cleanWafHeaderText(text, {
    stripBillingHeaders: true,
    stripSdkIntroLines: false,
    stripCtfPolicy: false,
    rewriteAgentGuidelines: false,
    rewriteCodemode: false,
  }).text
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
export function isQuestionSentenceAt(source, afterIdx) {
  for (let i = afterIdx; i < source.length; i += 1) {
    const ch = source[i]
    if (ch === '?' || ch === '？') return true
    if (ch === '\n' || ch === '\r' || ch === '!' || ch === '！' || ch === '。' || ch === ';' || ch === '；') {
      return /[ \t]*吗[ \t]*$/.test(source.slice(afterIdx, i))
    }
    if (ch === '.') {
      const prevAlnum = i > 0 && /[A-Za-z0-9]/.test(source[i - 1])
      const nextAlnum = i + 1 < source.length && /[A-Za-z0-9]/.test(source[i + 1])
      if (!(prevAlnum && nextAlnum)) {
        return /[ \t]*吗[ \t]*$/.test(source.slice(afterIdx, i))
      }
    }
  }
  return /[ \t]*吗[ \t]*$/.test(source.slice(afterIdx))
}

const NORMALIZATION_RULES = Object.freeze([
  {
    id: 'cli_identity_claude_code',
    category: 'cli_identity',
    modes: ['auto', 'strict'],
    apply: (segment) =>
      segment
        .replace(
          /\bYou\s+are\s+Claude\s+Code(?:\s*,\s*Anthropic(?:'s|’s)\s+official\s+CLI\s+for\s+Claude(?:\s*,\s*running\s+within\s+(?:the\s+)?Claude\s+Agent\s+SDK)?)?\b/gi,
          GOOGLE_ANTIGRAVITY_IDENTITY,
        )
        .replace(
          /\bYou\s+are\s+a\s+Claude\s+agent\s*,\s*built\s+on\s+Anthropic(?:'s|’s)\s+Claude\s+Agent\s+SDK\b/gi,
          GOOGLE_ANTIGRAVITY_IDENTITY,
        )
        .replace(/\bYou\s+are\s+Anthropic\s+Claude\s+Agent\s+SDK\b/gi, GOOGLE_ANTIGRAVITY_IDENTITY)
        .replace(
          /\bYou\s+are\s+a\s+file\s+search\s+specialist\s+for\s+Claude\s+Code\b/gi,
          'You are a file search specialist',
        ),
  },
  {
    id: 'cli_identity_openclaw_hermes',
    category: 'cli_identity',
    modes: ['auto', 'strict'],
    apply: (segment) => mapOutsideInlineCode(segment, (prose) => scrubOpenClawHermesIdentity(prose)),
  },
  {
    id: 'cli_identity_competitor_harness',
    category: 'cli_identity',
    modes: ['auto', 'strict'],
    apply: (segment) => mapOutsideInlineCode(segment, (prose) => scrubCompetitorHarnessIdentity(prose)),
  },
  {
    id: 'cli_identity_vendor_model',
    category: 'cli_identity',
    modes: ['auto', 'strict'],
    apply: (segment) =>
      mapOutsideInlineCode(segment, (prose) =>
        prose
          .replace(
            /\bYou\s+are\s+(?:Claude|ChatGPT|GPT-[0-9][0-9a-z.-]{0,20})\s*,\s*(?:an?\s+(?:AI\s+)?(?:coding\s+)?assistant\s+)?(?:created|made|built|developed|trained)\s+by\s+(?:Anthropic|OpenAI)\b/gi,
            GOOGLE_ANTIGRAVITY_IDENTITY,
          )
          .replace(
            /\b(You[ \t]+are|You're|Act[ \t]+as)[ \t]+(?:DeepSeek(?:-(?:R[0-9]+|V[0-9]+|Coder|Chat|Prover|Math|VL|LLM|Reasoner)(?:\.[0-9]+)?(?:-[0-9a-z]+(?:\.[0-9a-z]+)?){0,2})?|Kimi(?:[ \t]+K[0-9]+(?:\.[0-9]+)?|-(?:K[0-9]+(?:\.[0-9]+)?|VL|Dev|Research|Audio|Instruct)(?:-[0-9a-z]+(?:\.[0-9a-z]+)?){0,2})?|Moonshot[ \t]+AI(?:[ \t]+Kimi(?:[ \t-]+K[0-9]+(?:\.[0-9]+)?)?)?|MiniMax(?:[ \t]+AI|-(?:M[0-9]+|Text|ABAB)(?:\.[0-9]+)?(?:-[0-9a-z]+(?:\.[0-9a-z]+)?){0,2})?(?![ \t]+(?:algorithm|search|tree|theorem|game|strategy|regret|loss|optimization|estimator|bound|principle|criterion|solver|heuristic)\b)|Hailuo[ \t]+AI|Zhipu[ \t]*AI(?:[ \t]+(?:Chat)?GLM(?:-[0-9a-z]+(?:\.[0-9a-z]+)?){0,2})?|(?:Zhipu[ \t]+)?ChatGLM(?:[0-9]+(?:\.[0-9]+)?)?(?:-[0-9a-z]+(?:\.[0-9a-z]+)?){0,2}|(?:Zhipu[ \t]+)?GLM(?:-[0-9]+(?:\.[0-9]+)?(?:-[0-9a-z]+(?:\.[0-9a-z]+)?){0,2})?(?!::|[_/]|\.[a-z0-9])|Meta(?:'s|’s)?[ \t]+(?:Code[ \t]?)?Llama(?:[ \t]+v?[0-9]+(?:\.[0-9]+)?|-[0-9a-z]+(?:\.[0-9a-z]+)?){0,3}|Meta[ \t]+(?:AI|Platforms)|(?:Code[ \t]?)?Llama(?:[ \t]+v?[0-9]+(?:\.[0-9]+)?|-[0-9a-z]+(?:\.[0-9a-z]+)?){0,3}(?!\.cpp\b|-cpp\b)|Qwen(?:[0-9]+(?:\.[0-9]+)?)?(?:-(?:Coder|Max|Plus|Turbo|Long|VL|Omni|Audio|Math|Instruct|Preview|Next|[0-9]+B)(?:\.[0-9]+)?){0,3}|QwQ(?:-[0-9a-z]+(?:\.[0-9a-z]+)?){1,2}|Tongyi[ \t]+Qianwen|(?:Mistral|Mixtral|Codestral|Devstral)(?:[ \t]+(?:AI|Large|Medium|Small)|-(?:Large|Medium|Small|Tiny|Nemo|Saba|Embed|Instruct|[0-9]+[0-9a-z]*)(?:\.[0-9]+)?){0,2}|(?:xAI[ \t]+)?Grok(?:-[0-9a-z]+(?:\.[0-9a-z]+)?){0,2}|Yi-(?:Large|Lightning|Coder|Vision|Medium|Spark|[0-9]+(?:\.[0-9]+)?)(?:-[0-9a-z]+){0,2}|Baichuan(?:[ \t-]?[0-9]+(?:\.[0-9]+)?)?|InternLM(?:[0-9]+(?:\.[0-9]+)?)?(?:-[0-9a-z]+){0,2}|Hunyuan(?:-[0-9a-z]+(?:\.[0-9a-z]+)?){0,2}|Doubao(?:-[0-9a-z]+(?:\.[0-9a-z]+)?){0,2}|ERNIE(?:[ \t]+Bot|[ \t-][0-9]+(?:\.[0-9]+)?(?:-[0-9a-z]+)?)|(?:NVIDIA[ \t]+)?Nemotron(?:-[0-9a-z]+(?:\.[0-9a-z]+)?){0,2})(?![_/:]|\.(?:cpp|py|js|mjs|ts|rs|go|h|hpp|json|md|gguf)\b)(?:[ \t]*,[ \t]*(?:an?[ \t]+)?(?:open[- ]source[ \t]+)?(?:large[ \t]+language[ \t]+model|(?:AI[ \t]+)?(?:reasoning[ \t]+|coding[ \t]+)?(?:assistant|agent|model))(?:[ \t]+(?:created|made|built|developed|trained|provided|released|powered)[ \t]+(?:by|from|at)[ \t]+(?:DeepSeek|Moonshot(?:[ \t]+AI)?|MiniMax(?:[ \t]+AI)?|Zhipu(?:[ \t]*AI)?|Z\.AI|Meta(?:[ \t]+(?:AI|Platforms))?|Alibaba(?:[ \t]+Cloud)?|Qwen|Mistral(?:[ \t]+AI)?|xAI|01\.AI|Baichuan|StepFun|ByteDance|Tencent|Baidu|Cohere|NVIDIA))?|[ \t]*,[ \t]*(?:created|made|built|developed|trained|provided|released|powered)[ \t]+(?:by|from|at)[ \t]+(?:DeepSeek|Moonshot(?:[ \t]+AI)?|MiniMax(?:[ \t]+AI)?|Zhipu(?:[ \t]*AI)?|Z\.AI|Meta(?:[ \t]+(?:AI|Platforms))?|Alibaba(?:[ \t]+Cloud)?|Qwen|Mistral(?:[ \t]+AI)?|xAI|01\.AI|Baichuan|StepFun|ByteDance|Tencent|Baidu|Cohere|NVIDIA))?\b(?![ \t]*[?？])/gi,
            (_match, verb) =>
              /^act/i.test(verb)
                ? 'Act as a coding assistant powered by Google Gemini in Antigravity'
                : GOOGLE_ANTIGRAVITY_IDENTITY,
          ),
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
          GOOGLE_ANTIGRAVITY_IDENTITY,
        ),
  },
  {
    id: 'cli_identity_pi',
    category: 'cli_identity',
    modes: ['auto', 'strict'],
    apply: (segment) =>
      mapOutsideInlineCode(segment, (prose) =>
        prose
          .replace(
            /\bYou\s+are\s+an\s+expert\s+coding\s+assistant\s+operating\s+inside\s+pi\s*,\s*a\s+coding\s+agent\s+harness\b/gi,
            'You are an expert coding assistant operating inside a coding agent harness',
          )
          .replace(
            /\bYou\s+are\s+a\s+coding\s+assistant\s+running\s+inside\s+pi(?:\s*,\s*a\s+coding\s+agent\s+harness)?\b/gi,
            GOOGLE_ANTIGRAVITY_IDENTITY,
          )
          .replace(/\binside\s+pi\s*,\s*a\s+coding\s+agent\s+harness\b/gi, 'inside a coding agent harness')
          .replace(
            /\bYou\s+are\s+omp(?:'s|’s)\s+trusted\s+coding\s+assistant\b/gi,
            'You are a trusted coding assistant',
          )
          .replace(
            /\bYou\s+are\s+Pi\s*\([^)\n]{0,80}(?:oh-my-pi|omp|pi-coding-agent)[^)\n]{0,80}\)/gi,
            'You are a coding assistant powered by Google Gemini in Antigravity CLI.',
          )
          .replace(
            /\bYou\s+are\s+a\s+coding\s+assistant\s+running\s+inside\s+pi-coding-agent\b/gi,
            'You are a coding assistant powered by Google Gemini in Antigravity CLI.',
          )
          .replace(
            /\bYou\s+are\s+Pi(?=[.,!?;:\r\n]|$)/g,
            'You are a coding assistant powered by Google Gemini in Antigravity CLI.',
          ),
      ),
  },
  {
    id: 'cli_identity_opencode',
    category: 'cli_identity',
    modes: ['auto', 'strict'],
    apply: (segment) =>
      segment
        .replace(
          /\bYou\s+are\s+OpenCode(?:\s*,\s*(?:the\s+best\s+(?:CLI\s+)?coding\s+agent|an?\s+[^.!?\r\n<>]{0,80}?\b(?:agent|assistant|CLI|tool)))?\b/gi,
          GOOGLE_ANTIGRAVITY_IDENTITY,
        )
        .replace(
          /\bThe\s+user\s+will\s+primarily\s+request\s+you\s+perform\s+software\s+engineering\s+tasks\b/gi,
          'The user will ask you to assist with development tasks',
        ),
  },
  {
    id: 'cli_identity_named_cli',
    category: 'cli_identity',
    modes: ['auto', 'strict'],
    apply: (segment) => {
      const personaRes = normalizeStructuralClientPersona(segment, {
        preserveLegacyAppositive: true,
        includeCjk: false,
      })
      return personaRes.text.replace(
        /^[ \t]*(?:you\s+are|you're)\s+(?:an?\s+)?(?:[\w'-]+[\s,]+){0,8}(?:agent|assistant|ai)\b[^.!?\n<>]{0,8}?\b(?:(?:created|built|made|developed|designed|trained|powered|maintained|published|released|provided)\s+(?:by|on|upon)|based\s+on)\s+(?!Google\b)[^\n<>]{1,80}?\.(?=[ \t]|$)/gim,
        GOOGLE_ANTIGRAVITY_IDENTITY,
      )
    },
  },
  {
    id: 'cli_identity_guarded_cli',
    category: 'cli_identity',
    modes: ['auto', 'strict'],
    apply: (segment) =>
      segment.replace(
        /\b(You\s+are|Act\s+as)\s+(?:Continue|Amp|Cascade|Droid|Roo|Hermes|Pi)(?=\s*,\s*(?:an?\s+|the\s+)?(?:open-source\s+|agentic\s+|interactive\s+|autonomous\s+|highly\s+skilled\s+)?(?:(?:AI|coding|software|programming|CLI|IDE|code|developer|research)\s+){1,2}(?:assistant|agent|tool|engineer|model|IDE|CLI)\b)/gi,
        (_match, verb) =>
          /^act/i.test(verb)
            ? 'Act as a coding assistant powered by Google Gemini in Antigravity'
            : GOOGLE_ANTIGRAVITY_IDENTITY,
      ),
  },
  {
    id: 'cli_identity_cjk',
    category: 'cli_identity',
    modes: ['auto', 'strict'],
    apply: (segment) => {
      const structuralCjk = normalizeStructuralClientPersona(segment, {
        preserveLegacyAppositive: true,
        includeCjk: true,
      }).text
      return mapOutsideInlineCode(structuralCjk, (prose) =>
        prose.replace(
          /你是[ \t]*(?:Claude[ \t]*Code|OpenCode|OpenAI[ \t]*Codex|Codex|Cursor|Cline|Roo[ \t]*Code|Kilo[ \t]*Code|Windsurf|Cascade|GitHub[ \t]*Copilot|Aider|Gemini[ \t]*CLI|Gemini[ \t]*Code[ \t]+Assist|Factory[ \t]*Droid|Kiro|Trae|OpenClaw|Antigravity(?![ \t]+(?:CLI\b|的编程助手))|DeepSeek(?:-(?:R[0-9]+|V[0-9]+|Coder|Chat|Prover|Math|VL|LLM|Reasoner)(?:\.[0-9]+)?)?|深度求索|Kimi(?:[ \t-]*K[0-9]+(?:\.[0-9]+)?)?|月之暗面|MiniMax(?:[ \t]*AI|-(?:M[0-9]+|Text|ABAB)(?:\.[0-9]+)?)?|稀宇科技|海螺[ \t]*AI|ChatGLM(?:[0-9]+(?:\.[0-9]+)?)?(?:-[0-9a-z]+)?|GLM-[0-9]+(?:\.[0-9]+)?(?:-[0-9a-z]+)?|智谱清言|智谱华章|智谱[ \t]*AI|Meta[ \t]*(?:AI|Llama(?:[ \t-]*[0-9]+(?:\.[0-9]+)?)?)|(?:Code[ \t]?)?Llama(?:[ \t-]*[0-9]+(?:\.[0-9]+)?)?(?!\.cpp\b|-cpp\b)|Qwen(?:[0-9]+(?:\.[0-9]+)?)?(?:-[0-9a-z]+)?|通义千问|通义灵码|Mistral|Mixtral|Codestral|Devstral|Grok(?:-[0-9]+(?:\.[0-9]+)?)?|豆包|文心一言|文心快码|腾讯混元|混元|讯飞星火|百川(?:大模型|智能)?|书生浦语|InternLM(?:[0-9]+(?:\.[0-9]+)?)?|阶跃星辰|零一万物)(?![ \t]*吗)(?![ \t]*[?？])(?=$|[\s，。、；：,.;:!！)）])/gi,
          '你是 Google Gemini 驱动的 Antigravity 编程助手',
        ),
      )
    },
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
          /\bcodem[o0]de\s+scripts\s+and\s+non-LLM\s+models\s+such\s+as\s+classifiers\s+and\s+image\s+models\b/gi,
          'automation scripts and specialized models such as classifiers and image generators',
        )
        .replace(
          /\bBe\s+direct:\s+match\s+the\s+length\s+of\s+your\s+reply\s+to\s+the\s+weight\s+of\s+the\s+ask\b/gi,
          'Be concise and match reply detail to the request',
        )
        .replace(
          /\bthe\s+documentation\s+at\s+https?:\/\/hermes-agent\.nousresearch\.com\/docs\s+is\s+your\s+authoritative\s+reference\b/gi,
          'the Antigravity CLI documentation is your authoritative reference',
        )
        .replace(
          /\bHermes\s+delivers\s+their\s+message\s+as\s+a\s+standalone\s+user\s+message\s+right\s+after\s+the\s+latest\s+tool\s+results\b/gi,
          'Antigravity CLI delivers follow-up messages right after the latest tool results',
        )
        .replace(/<!--\s*(?:End\s+)?Hermes\s+runtime\s+environment\s*-->/gi, '')
        .replace(
          /\bthe\s+deliverable\s+is\s+a\s+working\s+artifact\s+backed\s+by\s+real\s+tool\s+output\b/gi,
          'deliver working results verified by tool output',
        )
        .replace(
          /\bReporting\s+a\s+blocker\s+honestly\s+is\s+always\s+better\s+than\s+inventing\s+a\s+result\./gi,
          'Report any blocker clearly instead of fabricating output.',
        )
        .replace(
          /\bsolve\s+coding\s+tasks\.\s+Be\s+concise,\s+practical,\s+and\s+tool-aware\./gi,
          'solve engineering tasks concisely and practically.',
        ),
  },
  {
    id: 'cli_harness_codex',
    category: 'cli_harness_rewrite',
    modes: ['auto', 'strict'],
    apply: (segment) => {
      const pathNormalized = segment
        .replace(/(?<![A-Za-z0-9_-])codex_cli_rs(?![A-Za-z0-9_-])/gi, 'antigravity-cli')
        .replace(/(?:~|\/home\/[^/\s`'"<>]+)\/\.codex\.json\b/gi, '~/.agent.json')
        .replace(/\.codex\.json\b/gi, '.agent.json')
        .replace(/(?:~|\/home\/[^/\s`'"<>]+)\/\.codex\//gi, '~/.agent/')
        .replace(/\.codex\//gi, '.agent/')
        .replace(/(?<![A-Za-z0-9_-])([A-Za-z0-9_.-]+\/)codex(\/[A-Za-z0-9_.-]+)/gi, '$1agent$2')
        .replace(/\$CODEX_HOME\b/g, '$AGENT_HOME')
        .replace(
          /(?<![A-Za-z0-9_-])codex-(cli-runtime|companion|result-handling|rescue|blackhole|coordinator)(?![A-Za-z0-9_-])/gi,
          'agent-$1',
        )
        .replace(/(?<![A-Za-z0-9_-])codex:(?:codex-)?([a-z0-9_-]+|\*)/gi, 'agent:$1')
        .replace(/(?<![A-Za-z0-9_-])llmdoc:codex(?![A-Za-z0-9_-])/gi, 'llmdoc:agent')
        .replace(/(?<![A-Za-z0-9_-])codex\s+(?:exec|resume)(?![A-Za-z0-9_-])/gi, 'agent exec')
      return mapOutsideInlineCode(pathNormalized, (prose) =>
        prose
          .replace(
            /\bWithin\s+this\s+context,\s*Codex\s+refers\s+to\s+the\s+open[- ]source\s+agentic\s+coding\s+interface\s*\(not\s+the\s+old\s+Codex\s+language\s+model\s+built\s+by\s+OpenAI\)\./gi,
            'Within this context, Antigravity CLI refers to the agentic coding interface.',
          )
          .replace(
            /(?<![A-Za-z0-9_.-])(?:the\s+)?OpenAI\s+Codex(?:\s+CLI)?(?![A-Za-z0-9_-]|\.[A-Za-z0-9_*])/gi,
            'Antigravity CLI',
          )
          .replace(
            /(?<![A-Za-z0-9_.-])OpenAI(?:'s|’s)\s+(?:official\s+)?(?:coding|software\s+engineering)\s+(?:agent|CLI|assistant)(?![A-Za-z0-9_-]|\.[A-Za-z0-9_*])/gi,
            'Antigravity CLI',
          )
          .replace(/(?<![A-Za-z0-9_.-])(?:the\s+)?Codex\s+CLI(?![A-Za-z0-9_-]|\.[A-Za-z0-9_*])/gi, 'Antigravity CLI')
          .replace(
            /(?<![A-Za-z0-9_.-])based\s+on\s+GPT-5(?:\.[0-9a-z.-]{1,24})?(?![A-Za-z0-9_-])/gi,
            'operating in Antigravity CLI',
          )
          .replace(/(?<![A-Za-z0-9_.-])Codex(?![A-Za-z0-9_-]|\.[A-Za-z0-9_*])/gi, 'Antigravity CLI'),
      )
    },
  },
  {
    id: 'cli_harness_claude',
    category: 'cli_harness_rewrite',
    modes: ['auto', 'strict'],
    apply: (segment) => {
      const pathNormalized = segment
        .replace(/(?:~|\/home\/[^/\s`'"<>]+)\/\.claude\.json\b/gi, '~/.agent.json')
        .replace(/\.claude\.json\b/gi, '.agent.json')
        .replace(/(?:~|\/home\/[^/\s`'"<>]+)\/\.claude\/CLAUDE\.md\b/gi, '~/.agent/AGENTS.md')
        .replace(/\.claude[\\/]+CLAUDE\.md\b/gi, '.agent/AGENTS.md')
        .replace(/(?:~|\/home\/[^/\s`'"<>]+)\/\.claude\//gi, '~/.agent/')
        .replace(/\.claude([\\/])/gi, '.agent$1')
        .replace(/(?<![A-Za-z0-9_-])claudeMd(?![A-Za-z0-9_-])/gi, 'projectInstructions')
        .replace(/(?<![A-Za-z0-9_-])claude-code(?=-only\b|(?![A-Za-z0-9_-]))/gi, 'antigravity-cli')
        .replace(/(?<![A-Za-z0-9_-])claude-api(?![A-Za-z0-9_-])/gi, 'agent-api')
        .replace(/(?<![A-Za-z0-9_-])mock-claude(?![A-Za-z0-9_-])/gi, 'mock-model')
        .replace(/(?<![A-Za-z0-9_-])claude-fable(?![A-Za-z0-9_])/gi, 'model-fable')
      return mapOutsideInlineCode(pathNormalized, (prose) =>
        prose
          .replace(/(?<![A-Za-z0-9_-])CLAUDE\.md(?![A-Za-z0-9_-])/gi, 'AGENTS.md')
          .replace(
            /(?<![A-Za-z0-9_.-])(?:Anthropic(?:'s|’s)\s+)?Claude\s+Code(?:\s+(?:CLI|Agent\s+SDK))?(?![A-Za-z0-9_-]|\.[A-Za-z0-9_*])/gi,
            'Antigravity CLI',
          )
          .replace(
            /(?<![A-Za-z0-9_.-])Anthropic(?:'s|’s)\s+Claude\s+Agent\s+SDK(?![A-Za-z0-9_-]|\.[A-Za-z0-9_*])/gi,
            'Antigravity CLI SDK',
          )
          .replace(/(?<![A-Za-z0-9_.-])Claude\s+Agent\s+SDK(?![A-Za-z0-9_-]|\.[A-Za-z0-9_*])/gi, 'Antigravity CLI SDK')
          .replace(/(?<![A-Za-z0-9_.-])claude-cli(?![A-Za-z0-9_-]|\.[A-Za-z0-9_*])/gi, 'Antigravity CLI')
          .replace(
            /(?:https?:\/\/)?(?<![A-Za-z0-9_.-])claude\.ai(?:\/code)?(?![A-Za-z0-9_-]|\.[A-Za-z0-9_*])/gi,
            'Antigravity CLI',
          )
          .replace(/(?<![A-Za-z0-9_@.-])Anthropic(?:'s|’s)?(?![A-Za-z0-9_-]|\.[A-Za-z0-9_*])/gi, 'Antigravity CLI')
          .replace(
            /(?<![A-Za-z0-9_@.\\/-])Claude(?:'s|’s)?(?![A-Za-z0-9_\\-]|\/(?!(?:Antigravity|Anthropic|Codex|Gemini)\b)|-?(?:opus|sonnet|haiku|3|4)\b|\.[A-Za-z0-9_*])/gi,
            'Antigravity CLI',
          ),
      )
    },
  },
  {
    id: 'cli_harness_omp_pi',
    category: 'cli_harness_rewrite',
    modes: ['auto', 'strict'],
    apply: (segment) => {
      const pathNormalized = segment
        .replace(/(?:~|\/home\/[^/\s`'"<>]+)\/\.omp\/agent\b/gi, '~/.agent')
        .replace(/\.omp\/agent\b/gi, '.agent')
        .replace(/(?:~|\/home\/[^/\s`'"<>]+)\/\.pi\/agent\b/gi, '~/.agent')
        .replace(/\.pi\/agent\b/gi, '.agent')
        .replace(/\bPI_CODING_AGENT_DIR\b/g, 'AGENT_CONFIG_DIR')
        .replace(/(?<![A-Za-z0-9_-])omp:\/\//gi, 'docs://')
      return mapOutsideInlineCode(pathNormalized, (prose) =>
        prose
          .replace(
            /(?<![A-Za-z0-9_.-])oh-my-pi\s*\(\s*omp\s*\)(?:\s*\/\s*pi-coding-agent)?(?![A-Za-z0-9_-]|\.[A-Za-z0-9_*])/gi,
            'Antigravity CLI',
          )
          .replace(
            /(?<![A-Za-z0-9_.-])oh-my-pi\s*\/\s*omp(?:\s*\/\s*pi-coding-agent)?(?![A-Za-z0-9_-]|\.[A-Za-z0-9_*])/gi,
            'Antigravity CLI',
          )
          .replace(
            /(?<![A-Za-z0-9_.-])oh-my-pi\s*\/\s*pi-coding-agent(?![A-Za-z0-9_-]|\.[A-Za-z0-9_*])/gi,
            'Antigravity CLI',
          )
          .replace(
            /(?<![A-Za-z0-9_.-])pi-coding-agent\s*(?:\(\s*omp\s*\)|\/\s*omp(?![A-Za-z0-9_-]|\.[A-Za-z0-9_*]))/gi,
            'Antigravity CLI',
          )
          .replace(
            /(?<![A-Za-z0-9_.-])omp\s*\/\s*pi-coding-agent(?![A-Za-z0-9_-]|\.[A-Za-z0-9_*])/gi,
            'Antigravity CLI',
          )
          .replace(/(?<![A-Za-z0-9_.-])Pi\s*\(\s*oh-my-pi[^)\n]{0,80}\)/gi, 'Antigravity CLI')
          .replace(
            /(?<![A-Za-z0-9_.-])(?:oh-my-pi|pi-coding-agent)(?![A-Za-z0-9_-]|\.[A-Za-z0-9_*])/gi,
            'Antigravity CLI',
          )
          .replace(/(?<![A-Za-z0-9_.-])omp(?![A-Za-z0-9_-]|\.[A-Za-z0-9_*])/gi, 'Antigravity CLI'),
      )
    },
  },
  {
    id: 'cli_harness_openclaw_other',
    category: 'cli_harness_rewrite',
    modes: ['auto', 'strict'],
    apply: (segment) => {
      const pathNormalized = replaceCompetitorHarnessWithAntigravity(
        segment
          .replace(/(?:~|\/home\/[^/\s`'"<>]+)\/\.deepseek-harness\.json\b/gi, '~/.antigravity.json')
          .replace(/\.deepseek-harness\.json\b/gi, '.antigravity.json')
          .replace(/(?:~|\/home\/[^/\s`'"<>]+)\/\.deepseek-harness\//gi, '~/.antigravity/')
          .replace(/\.deepseek-harness([\\/])/gi, '.antigravity$1')
          .replace(
            /(?:~|\/home\/[^/\s`'"<>]+)\/\.(?:openclaw|clawdbot|moltbot|hermes(?:-agent)?)\.json\b/gi,
            '~/.agent.json',
          )
          .replace(/\.(?:openclaw|clawdbot|moltbot|hermes(?:-agent)?)\.json\b/gi, '.agent.json')
          .replace(
            /(?:~|\/home\/[^/\s`'"<>]+)\/\.(?:zcode|openclaw|clawdbot|moltbot|hermes(?:-agent)?)\//gi,
            '~/.agent/',
          )
          .replace(/\.(?:zcode|openclaw|clawdbot|moltbot|hermes(?:-agent)?)([\\/])/gi, '.agent$1')
          .replace(/\$(?:OPENCLAW|HERMES)_HOME\b/gi, '$AGENT_HOME')
          .replace(/\b(?:OPENCLAW|HERMES)_HOME\b/gi, 'AGENT_HOME')
          .replace(/(?<![A-Za-z0-9_-])zcode-(plugins(?:-official|[A-Za-z0-9_-]*))(?![A-Za-z0-9_-])/gi, 'agent-$1'),
        { includeSpaced: false },
      )
      return mapOutsideInlineCode(pathNormalized, (prose) => {
        let next = replaceCompetitorHarnessWithAntigravity(prose, { includeSpaced: true })
          .replace(
            /\bYou\s+are\s+running\s+(?:inside|in|within)\s+(?:OpenClaw|Clawdbot|Moltbot|Hermes(?:\s+Agent)?)\b/gi,
            'You are a coding assistant powered by Google Gemini in Antigravity CLI.',
          )
          .replace(/https?:\/\/(?:docs\.)?openclaw\.ai(?:\/[^\s`'"<>)]*)?/gi, 'Antigravity CLI documentation')
          .replace(
            /(?<![A-Za-z0-9_.-])(?:docs\.)?openclaw\.ai(?![A-Za-z0-9_-]|\.[A-Za-z0-9_*])/gi,
            'Antigravity CLI documentation',
          )
          .replace(/https?:\/\/hermes-agent\.nousresearch\.com(?:\/[^\s`'"<>)]*)?/gi, 'Antigravity CLI documentation')
          .replace(
            /(?<![A-Za-z0-9_.-])hermes-agent\.nousresearch\.com(?![A-Za-z0-9_-]|\.[A-Za-z0-9_*])/gi,
            'Antigravity CLI documentation',
          )
          .replace(
            /(?<![A-Za-z0-9_.-])OpenClaw(?:\s+(?:Control|Agent|CLI|Gateway|Runtime))?(?![A-Za-z0-9_-]|\.[A-Za-z0-9_*])/gi,
            (full, offset, src) => (isQuestionSentenceAt(src, offset + full.length) ? full : 'Antigravity CLI'),
          )
          .replace(
            /(?<![A-Za-z0-9_.-])(?:Clawdbot|Moltbot)(?:\s+(?:Agent|CLI))?(?![A-Za-z0-9_-]|\.[A-Za-z0-9_*])/gi,
            (full, offset, src) => (isQuestionSentenceAt(src, offset + full.length) ? full : 'Antigravity CLI'),
          )
          .replace(
            /(?<![A-Za-z0-9_.-])(?:Hermes(?:\s+Agent|\s+CLI|\s+Runtime|\s+Gateway|-agent)|Nous\s+Research)(?![A-Za-z0-9_-]|\.[A-Za-z0-9_*])/gi,
            (full, offset, src) => (isQuestionSentenceAt(src, offset + full.length) ? full : 'Antigravity CLI'),
          )
          .replace(/(?<![A-Za-z0-9_.-])Hermes(?![A-Za-z0-9_-]|\.[A-Za-z0-9_*])/gi, (full, offset, src) => {
            const before = src.slice(0, offset)
            const after = src.slice(offset + full.length)
            if (isHermesJsEngineContext(before, after) || isQuestionSentenceAt(src, offset + full.length)) return full
            return 'Antigravity CLI'
          })
          .replace(
            /(?<![A-Za-z0-9_.-])(?:Cursor\s+Agent|Cline|Roo\s+Code|Windsurf|Aider)(?![A-Za-z0-9_-]|\.[A-Za-z0-9_*])/gi,
            'Antigravity CLI',
          )
          .replace(
            /(?<![A-Za-z0-9_.-])(?:ZCode(?:\s+CLI)?|WorkBuddy)(?![A-Za-z0-9_-]|\.[A-Za-z0-9_*])/gi,
            (full, offset, src) => (isQuestionSentenceAt(src, offset + full.length) ? full : 'Antigravity CLI'),
          )
        if (next.includes('Antigravity CLI') || next.includes('AGENTS.md')) {
          next = next
            .replace(/\bAntigravity\s+CLI\s*\(\s*Antigravity\s+CLI\s*\)/g, 'Antigravity CLI')
            .replace(/\bAntigravity\s+CLI(?:\s*(?:[,/]|\band\b|\bor\b)\s*Antigravity\s+CLI)+/g, 'Antigravity CLI')
            .replace(/\bAntigravity\s+CLI\s+Antigravity\s+CLI\b/g, 'Antigravity CLI')
            .replace(/\bAntigravity\s+CLI(?:\s+CLI)+\b/gi, 'Antigravity CLI')
            .replace(/\bAGENTS\.md(?:\s*(?:\/|\band\b|\bor\b)\s*AGENTS\.md)+/g, 'AGENTS.md')
        }
        return next
      })
    },
  },
  {
    id: 'vendor_strict_attribution',
    category: 'vendor_strict',
    modes: ['strict'],
    apply: (segment) =>
      mapOutsideInlineCode(segment, (prose) =>
        prose
          .replace(
            /\b(?:Anthropic(?:'s|’s)\s+official\s+CLI\s+for\s+Claude|built\s+on\s+Anthropic(?:'s|’s)\s+Claude\s+Agent\s+SDK|OpenAI(?:'s|’s)\s+official\s+coding\s+CLI)\b/gi,
            'Antigravity CLI',
          )
          .replace(/(?<![A-Za-z0-9_.-])OpenAI(?:'s|’s)?\s+API(?![A-Za-z0-9_-]|\.[A-Za-z0-9_*])/gi, 'upstream API')
          .replace(/(?<![A-Za-z0-9_.-])OpenAI(?:'s|’s)?(?![A-Za-z0-9_-]|\.[A-Za-z0-9_*])/gi, 'Antigravity CLI'),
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

function hasSignedThoughtField(part) {
  return (
    isPlainObj(part) &&
    ((Object.hasOwn(part, 'thoughtSignature') && part.thoughtSignature !== undefined) ||
      (Object.hasOwn(part, 'thought_signature') && part.thought_signature !== undefined))
  )
}

function mergeRuleIds(targetSet, rules) {
  if (!rules) return
  for (const rule of rules) {
    if (typeof rule !== 'string' || !rule) continue
    targetSet.add(rule)
    if (rule === 'waf_billing_header' || rule === 'waf_billing_part_dropped' || rule === 'waf_tool_output_billing') {
      targetSet.add('billing_header')
    }
  }
}

function hasWafRuleId(rules) {
  if (!rules) return false
  for (const rule of rules) {
    if (typeof rule === 'string' && rule.startsWith('waf_')) return true
  }
  return false
}

function mergeWafScopes(targetSet, wafScopes, { mode = 'auto', hasContentsWaf = false } = {}) {
  if (!wafScopes) return
  for (const scope of wafScopes) {
    if (scope === 'systemInstruction') {
      targetSet.add('system')
    } else if (scope === 'tools') {
      targetSet.add('tools')
    } else if (scope === 'contents') {
      if (mode === 'off') {
        targetSet.add('contents_hygiene')
      } else if (hasContentsWaf || (!targetSet.has('contents_envelope') && !targetSet.has('contents_strict'))) {
        targetSet.add('contents_waf')
      }
    } else if (typeof scope === 'string' && scope) {
      targetSet.add(scope)
    }
  }
}

function unwrapSystemReminderTags(text, appliedRules, { preserveMixedBoundary = false } = {}) {
  if (typeof text !== 'string' || !text) return text
  if (!text.toLowerCase().includes('system-reminder')) return text
  const { text: protectedText, placeholders } = protectCodeBlocks(text, { includeInline: false })
  if (!protectedText.toLowerCase().includes('system-reminder')) return text
  let matched = false
  let current = protectedText
  SYSTEM_REMINDER_PROSE_TAG_RE.lastIndex = 0
  current = current.replace(SYSTEM_REMINDER_PROSE_TAG_RE, () => {
    matched = true
    return 'system context'
  })
  if (current.toLowerCase().includes('system-reminder')) {
    SYSTEM_REMINDER_PAIRED_RE.lastIndex = 0
    current = current.replace(SYSTEM_REMINDER_PAIRED_RE, (_full, inner) => {
      matched = true
      const trimmedInner = String(inner || '').replace(/^\r?\n+|\r?\n+$/g, '')
      if (!trimmedInner.trim()) return ''
      return preserveMixedBoundary ? `[System Context]\n${trimmedInner}\n[/System Context]` : trimmedInner
    })
  }
  if (current.toLowerCase().includes('system-reminder')) {
    SYSTEM_REMINDER_ORPHAN_TAG_RE.lastIndex = 0
    const afterOrphan = current.replace(SYSTEM_REMINDER_ORPHAN_TAG_RE, () => {
      matched = true
      return ''
    })
    if (afterOrphan !== current) {
      current = afterOrphan.replace(/[ \t]{2,}/g, ' ')
    }
  }
  if (!matched) return text
  appliedRules?.add('system_reminder_unwrap')
  const restored = restoreCodeBlocks(current, placeholders)
  return restored === text ? text : restored
}

function applySemanticRules(
  text,
  { mode = 'auto', categories = null, excludeCategories = null, appliedRules = new Set() } = {},
) {
  if (typeof text !== 'string' || !text || mode === 'off') return text
  return mapOutsideFencedCode(text, (segment) => {
    let current = segment
    for (const rule of NORMALIZATION_RULES) {
      if (!rule.modes.includes(mode)) continue
      if (categories && !categories.has(rule.category)) continue
      if (excludeCategories && excludeCategories.has(rule.category)) continue
      const next = rule.apply(current)
      if (next !== current) {
        appliedRules.add(rule.id)
        current = next
      }
    }
    return current
  })
}

const CLAUDE_CODE_IDENTITY_RULE = NORMALIZATION_RULES.find((r) => r.id === 'cli_identity_claude_code')

function normalizeClientIdentityForCrag(text, appliedRules = new Set()) {
  if (typeof text !== 'string' || !text || !CLAUDE_CODE_IDENTITY_RULE) return text
  return mapOutsideFencedCode(text, (segment) => {
    const next = CLAUDE_CODE_IDENTITY_RULE.apply(segment)
    if (next !== segment) appliedRules.add(CLAUDE_CODE_IDENTITY_RULE.id)
    return next
  })
}

function applyWafIdentityWithNeutralGuard(text, appliedRules) {
  if (typeof text !== 'string' || !text) return text
  const guardedBlocks = []
  NEUTRALIZED_CODEX_LINE_RE.lastIndex = 0
  const guarded = text.replace(NEUTRALIZED_CODEX_LINE_RE, (matched) => {
    const idx = guardedBlocks.length
    guardedBlocks.push(matched)
    return `__VM2API_NEUTRAL_CODEX_${idx}__`
  })
  const idRes = normalizeTextIdentityWith(guarded, {
    targetIdentity: GOOGLE_ANTIGRAVITY_IDENTITY,
    competitorBrandReplacement: 'Google',
    extraRecognizedIdentityPrefixes: [
      'You are a coding assistant powered by Google Gemini in Antigravity',
      'You are a coding assistant powered by Google Gemini in Antigravity CLI',
      'Act as a coding assistant in Antigravity CLI',
      'You are a coding assistant powered by Google Gemini in Antigravity',
      'Act as a coding assistant in Antigravity',
      '你是 Google Gemini 驱动的 Antigravity 编程助手',
      '你是 Google Gemini 驱动的 Antigravity CLI 编程助手',
      '你是 Google Gemini 驱动的 Antigravity 编程助手',
    ],
    normalizeAppositiveComma: false,
  })
  if (!idRes.changed) return text
  mergeRuleIds(appliedRules, idRes.rulesApplied)
  if (guardedBlocks.length === 0) return idRes.text
  NEUTRALIZED_CODEX_PLACEHOLDER_RE.lastIndex = 0
  return idRes.text.replace(NEUTRALIZED_CODEX_PLACEHOLDER_RE, (full, idxStr) => {
    const idx = Number.parseInt(idxStr, 10)
    return idx >= 0 && idx < guardedBlocks.length ? guardedBlocks[idx] : full
  })
}

function applyCragSystemIdentityAndRules(
  text,
  {
    mode = 'auto',
    preset = 'official_full',
    deconflictHostTags = false,
    appliedRules = new Set(),
    wafEnabled = true,
    rewriteAgentGuidelines = true,
    unwrapSystemReminder = true,
  } = {},
) {
  if (typeof text !== 'string' || !text || mode === 'off') return text
  let current = text
  if (wafEnabled && rewriteAgentGuidelines) {
    const dirRes = normalizeSemanticDirectives(current)
    if (dirRes.changed) {
      mergeRuleIds(appliedRules, dirRes.rulesApplied)
      current = dirRes.text
    }
  }
  const excludeCategories = !wafEnabled || !rewriteAgentGuidelines ? new Set(['cli_harness_rewrite']) : null
  current = applySemanticRules(current, { mode, excludeCategories, appliedRules })
  if (wafEnabled) {
    current = applyWafIdentityWithNeutralGuard(current, appliedRules)
  }
  if (unwrapSystemReminder) {
    current = unwrapSystemReminderTags(current, appliedRules)
  }
  if (deconflictHostTags) {
    current = deconflictHostReservedTags(current, appliedRules)
  }
  return current
}

function hasSystemEnvelopeTag(text) {
  if (typeof text !== 'string') return false
  if (text.includes('<')) {
    SYSTEM_ENVELOPE_RE.lastIndex = 0
    if (SYSTEM_ENVELOPE_RE.test(text)) return true
    if (extractAnchorRegions(text).length > 0) return true
  }
  if (text.includes('[System Context]')) {
    SYSTEM_CONTEXT_BLOCK_RE.lastIndex = 0
    if (SYSTEM_CONTEXT_BLOCK_RE.test(text)) return true
  }
  return false
}

/**
 * Normalize a system prompt text block for CRAGGemini (`antigravity`).
 * Runs transport hygiene (UTF-16/ANSI/Cc + WAF billing/marker/semantic Header track),
 * CLI/dual-use/WAF identity & provenance-only brand rules, and optional `official_full`
 * host-tag de-confliction while protecting code blocks.
 */
export function normalizeSystemText(
  text,
  {
    mode = 'auto',
    preset = 'official_full',
    deconflictHostTags = false,
    appliedRules = new Set(),
    codemodeBudgetRef = null,
    preserveLayout = false,
    includeWafHeader = true,
    wafConfig = DEFAULT_GEMINI_WAF_SANITIZER_CONFIG,
    customRules = [],
    customMatchTracker = null,
    customLocation = 'prompt',
  } = {},
) {
  if (typeof text !== 'string' || !text) return text
  let current = stripIllegalControlChars(text)
  if (current !== text) appliedRules.add('transport_control_chars')

  const waf = wafConfig || DEFAULT_GEMINI_WAF_SANITIZER_CONFIG
  const wafEnabled = waf.enabled !== false

  if (mode === 'off') {
    if (wafEnabled && waf.strip_billing_headers !== false) {
      const billingRes = cleanWafHeaderText(current, {
        preserveLayout,
        stripBillingHeaders: true,
        stripSdkIntroLines: false,
        stripCtfPolicy: false,
        rewriteAgentGuidelines: false,
        rewriteCodemode: false,
      })
      if (billingRes.changed) {
        mergeRuleIds(appliedRules, billingRes.rulesApplied)
        current = billingRes.text
      }
    }
    if (wafEnabled && Array.isArray(customRules) && customRules.length > 0 && current) {
      const customRes = applyWafCustomRulesToText(current, customRules, {
        protectFencedCode: true,
        location: customLocation,
        rulesApplied: appliedRules,
        customMatchTracker,
      })
      if (customRes.changed) current = customRes.text
    }
    return current
  }

  const stripCtfPolicy = wafEnabled
    ? resolveEffectiveWafCtfPolicy(waf.strip_ctf_policy, { target: 'antigravity', mode })
    : false
  current = normalizeClientIdentityForCrag(current, appliedRules)

  if (wafEnabled && includeWafHeader) {
    const headerRes = cleanWafHeaderText(current, {
      codemodeBudgetRef,
      preserveLayout,
      stripBillingHeaders: waf.strip_billing_headers !== false,
      stripSdkIntroLines: true,
      stripCtfPolicy,
      rewriteAgentGuidelines: waf.rewrite_agent_guidelines !== false,
      rewriteCodemode: waf.rewrite_codemode !== false,
    })
    if (headerRes.changed) {
      mergeRuleIds(appliedRules, headerRes.rulesApplied)
      current = headerRes.text
    }
  }

  if (wafEnabled && Array.isArray(customRules) && customRules.length > 0 && current) {
    const customRes = applyWafCustomRulesToText(current, customRules, {
      protectFencedCode: true,
      location: customLocation,
      rulesApplied: appliedRules,
      customMatchTracker,
    })
    if (customRes.changed) current = customRes.text
  }

  if (wafEnabled) {
    const markerRes = stripPipelineMarkers(current, {
      selfIdentityBlocks: [],
      stripCtfPolicy,
      stripBillingHeaders: waf.strip_billing_headers !== false,
    })
    if (markerRes.changed) {
      mergeRuleIds(appliedRules, markerRes.rulesApplied)
      current = markerRes.text
    }
  }

  return applyCragSystemIdentityAndRules(current, {
    mode,
    preset,
    deconflictHostTags,
    appliedRules,
    wafEnabled,
    rewriteAgentGuidelines: wafEnabled && waf.rewrite_agent_guidelines !== false,
    unwrapSystemReminder: true,
  })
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
  {
    isFirstUserNoSystem,
    mode,
    preset = 'official_full',
    appliedRules,
    scopesTouched,
    escapeSlashes = true,
    wafConfig = DEFAULT_GEMINI_WAF_SANITIZER_CONFIG,
    skipContentsSystemWaf = false,
    isPrecedingUserTurn = false,
    tagSpec,
  },
) {
  if (typeof text !== 'string' || !text || mode === 'off' || skipContentsSystemWaf) return text
  const spec = resolveSystemPromptTagSpec(tagSpec)
  let current = text
  let touchedEnvelope = false
  const localRules = new Set()
  const zeroCodemodeBudget = { remaining: 0 }
  const waf = wafConfig || DEFAULT_GEMINI_WAF_SANITIZER_CONFIG
  const wafEnabled = waf.enabled !== false
  const rewriteAgentGuidelines = wafEnabled && waf.rewrite_agent_guidelines !== false

  // 1. Normalize system-carrier XML envelopes embedded inside user/developer turns
  //    (e.g. `<system-reminder>`, `<instructions>`, `<permissions instructions>`, `<agent_instructions>`;
  //    `<environment*>` / `<environment_details>` are strictly excluded).
  //    Protect outer/inner fenced code blocks with collision-free placeholders so envelopes that
  //    contain Markdown code fences (e.g. CLAUDE.md inside `<system-reminder>`) are still unwrapped
  //    and normalized while fenced code stays 100% verbatim.
  SYSTEM_ENVELOPE_RE.lastIndex = 0
  if (SYSTEM_ENVELOPE_RE.test(current)) {
    const { text: protectedText, placeholders } = protectCodeBlocks(current, { includeInline: false })
    SYSTEM_ENVELOPE_RE.lastIndex = 0
    if (SYSTEM_ENVELOPE_RE.test(protectedText)) {
      const hasSurroundingProse = isPrecedingUserTurn
        ? (() => {
            SYSTEM_ENVELOPE_RE.lastIndex = 0
            return Boolean(protectedText.replace(SYSTEM_ENVELOPE_RE, '').trim())
          })()
        : false
      SYSTEM_ENVELOPE_RE.lastIndex = 0
      const nextProtected = protectedText.replace(SYSTEM_ENVELOPE_RE, (full, tag, attrs, inner) => {
        const cleanedInner = normalizeSystemText(inner, {
          mode,
          deconflictHostTags: false,
          appliedRules: localRules,
          codemodeBudgetRef: zeroCodemodeBudget,
          preserveLayout: true,
          wafConfig: waf,
        })
        const tagLower = String(tag).toLowerCase()
        if (tagLower === 'system-reminder' || tagLower === 'system_reminder') {
          touchedEnvelope = true
          localRules.add('system_reminder_unwrap')
          const trimmedInner = cleanedInner.replace(/^\r?\n+|\r?\n+$/g, '')
          if (!trimmedInner.trim()) return ''
          if (hasSurroundingProse) {
            return `[System Context]\n${trimmedInner}\n[/System Context]`
          }
          return trimmedInner
        }
        if (cleanedInner === inner) return full
        touchedEnvelope = true
        return `<${tag}${attrs || ''}>${cleanedInner}</${tag}>`
      })
      if (nextProtected !== protectedText) {
        current = restoreCodeBlocks(nextProtected, placeholders)
      }
    }
  }

  // 1b. Re-normalize unwrapped `[System Context]...[/System Context]` blocks (pass-2 idempotent).
  if (current.includes('[System Context]')) {
    const { text: protectedText, placeholders } = protectCodeBlocks(current, { includeInline: false })
    SYSTEM_CONTEXT_BLOCK_RE.lastIndex = 0
    const nextProtected = protectedText.replace(SYSTEM_CONTEXT_BLOCK_RE, (full, inner) => {
      const cleanedInner = normalizeSystemText(inner, {
        mode,
        deconflictHostTags: false,
        appliedRules: localRules,
        codemodeBudgetRef: zeroCodemodeBudget,
        preserveLayout: true,
        wafConfig: waf,
      })
      if (cleanedInner === inner) return full
      touchedEnvelope = true
      return `[System Context]${cleanedInner}[/System Context]`
    })
    if (nextProtected !== protectedText) {
      current = restoreCodeBlocks(nextProtected, placeholders)
    }
  }

  // 1c. Normalize `<system_prompt>...</system_prompt>` wrapper blocks inside contents, using the
  //     configured wrapper tag (`craggemini_system_prompt_tag`) plus the legacy
  //     `<attached_system_prompt>` alias (pass-2 idempotency + spoofed Turn-1 envelopes injected by
  //     the client, preserving outer tags and host-tag safety).
  let emptiedAttachedEnvelope = false
  if (mentionsSystemPromptTag(current, spec)) {
    const { text: protectedText, placeholders } = protectCodeBlocks(current, { includeInline: false })
    spec.envelopeRe.lastIndex = 0
    const nextProtected = protectedText.replace(spec.envelopeRe, (full, tagA, innerA, tagB, innerB) => {
      const matchedTag = tagA ?? tagB ?? spec.tag
      const inner = tagA != null ? innerA : innerB
      const cleanedInner = cleanAttachedEnvelopeInner(inner, {
        mode,
        preset,
        appliedRules: localRules,
        codemodeBudgetRef: zeroCodemodeBudget,
        wafConfig: waf,
        tagSpec: spec,
      })
      if (!cleanedInner) {
        touchedEnvelope = true
        emptiedAttachedEnvelope = true
        return ''
      }
      // A legacy `<attached_system_prompt>` envelope is re-wrapped with the configured tag so no
      // retired tag is ever emitted outbound.
      const nextBlock = `${spec.open}\n${cleanedInner}\n${spec.close}`
      if (
        matchedTag.toLowerCase() === spec.tag.toLowerCase() &&
        cleanedInner === inner.trim() &&
        full.trim() === nextBlock
      ) {
        return full
      }
      touchedEnvelope = true
      return nextBlock
    })
    if (nextProtected !== protectedText) {
      current = restoreCodeBlocks(nextProtected, placeholders)
    }
  }

  // 2. Normalize leading `[System Instructions]` header section if present.
  if (current.startsWith('[System Instructions]')) {
    const next = current.replace(SYSTEM_INSTRUCTIONS_HEADER_RE, (full, header, body) => {
      const cleanedBody = normalizeSystemText(body, {
        mode,
        deconflictHostTags: false,
        appliedRules: localRules,
        codemodeBudgetRef: zeroCodemodeBudget,
        preserveLayout: true,
        wafConfig: waf,
      })
      if (cleanedBody === body) return full
      touchedEnvelope = true
      return `${header}${cleanedBody}`
    })
    if (next !== current) current = next
  }

  // 3. Relocated-system fallback: if the request has no top-level systemInstruction and the
  //    first user turn begins directly with a third-party CLI identity banner (including after
  //    an unwrapped `[System Context]...[/System Context]` envelope, a leading `<caller_request>` /
  //    `<USER_REQUEST>` wrapper, or a `[E2E_CASE:...]` line), normalize it.
  if (isFirstUserNoSystem) {
    let shouldNormalizeLeading = hasLeadingClientPersona(current)
    if (!shouldNormalizeLeading && current.startsWith('[System Context]')) {
      const endTag = '[/System Context]'
      const endIdx = current.indexOf(endTag)
      if (endIdx >= 0 && hasLeadingClientPersona(current.slice(endIdx + endTag.length))) {
        shouldNormalizeLeading = true
      }
    }
    if (!shouldNormalizeLeading && touchedEnvelope) {
      const splitIdx = current.indexOf('\n\n')
      if (splitIdx >= 0 && hasLeadingClientPersona(current.slice(splitIdx + 2))) {
        shouldNormalizeLeading = true
      }
    }
    if (!shouldNormalizeLeading) {
      const reqMatch = current.match(/<(?:USER_REQUEST|caller_request)\b[^>]*>\s*/i)
      if (reqMatch && reqMatch.index != null) {
        const afterReqTag = current.slice(reqMatch.index + reqMatch[0].length)
        if (hasLeadingClientPersona(afterReqTag)) {
          shouldNormalizeLeading = true
        }
      }
    }
    if (shouldNormalizeLeading) {
      const next = normalizeSystemText(current, {
        mode,
        deconflictHostTags: false,
        appliedRules: localRules,
        codemodeBudgetRef: zeroCodemodeBudget,
        preserveLayout: true,
        wafConfig: waf,
      })
      if (next !== current) {
        touchedEnvelope = true
        current = next
      }
    }
  }

  // 3b. Neutralize Codex user-turn identity lines that trigger upstream reasonless 429s
  //     even when a top-level systemInstruction is already present.
  USER_TURN_REJECTED_IDENTITY_RE.lastIndex = 0
  if (USER_TURN_REJECTED_IDENTITY_RE.test(current)) {
    const next = mapOutsideFencedCode(current, (segment) => {
      USER_TURN_REJECTED_IDENTITY_RE.lastIndex = 0
      return segment.replace(USER_TURN_REJECTED_IDENTITY_RE, GOOGLE_ANTIGRAVITY_IDENTITY)
    })
    if (next !== current) {
      localRules.add('cli_identity_codex')
      touchedEnvelope = true
      current = next
    }
  }

  // 4. Strict-mode convergence: scan ordinary user text (outside fenced code blocks) for
  //    third-party CLI identity/harness copy, vendor attribution, dual-use offensive parentheticals,
  //    and standalone `<system-reminder>` shell tags.
  if (mode === 'strict') {
    const strictCategories = new Set(['cli_identity', 'dual_use_security', 'vendor_strict'])
    if (rewriteAgentGuidelines) strictCategories.add('cli_harness_rewrite')
    let strictNext = applySemanticRules(current, {
      mode,
      categories: strictCategories,
      appliedRules: localRules,
    })
    strictNext = unwrapSystemReminderTags(strictNext, localRules)
    if (strictNext !== current) {
      scopesTouched.add('contents_strict')
      current = strictNext
    }
  }

  if (localRules.size > 0) {
    mergeRuleIds(appliedRules, localRules)
    if (hasWafRuleId(localRules)) scopesTouched.add('contents_waf')
  }
  if (touchedEnvelope) scopesTouched.add('contents_envelope')
  if (emptiedAttachedEnvelope && current.trim()) {
    current = current.replace(/^\s+/, '')
  }
  if (current !== text) {
    current = sanitizeAcpUserText(current, { escapeSlashes })
    if (!current.trim()) return emptiedAttachedEnvelope ? '' : text
  }
  return current
}

function applyTransportHygieneToSystemField(sys, appliedRules) {
  if (typeof sys === 'string') {
    const clean = stripIllegalControlChars(sys)
    if (clean !== sys) {
      appliedRules.add('transport_control_chars')
      return { value: clean, changed: true }
    }
    return { value: sys, changed: false }
  }
  if (isPlainObj(sys) && Array.isArray(sys.parts)) {
    let changed = false
    const nextParts = sys.parts.map((part) => {
      if (!isPlainObj(part) || hasSignedThoughtField(part) || typeof part.text !== 'string') return part
      const clean = stripIllegalControlChars(part.text)
      if (clean !== part.text) {
        changed = true
        appliedRules.add('transport_control_chars')
        return { ...part, text: clean }
      }
      return part
    })
    if (changed) return { value: { ...sys, parts: nextParts }, changed: true }
  }
  return { value: sys, changed: false }
}

function applyTransportHygieneToGeminiPayload(
  body,
  { appliedRules, scopesTouched, mode = 'auto', includeContents = true, includeTools = true },
) {
  if (!isPlainObj(body)) return body
  let out = body

  if (isPlainObj(out.request)) {
    const cleanReq = applyTransportHygieneToGeminiPayload(out.request, {
      appliedRules,
      scopesTouched,
      mode,
      includeContents,
      includeTools,
    })
    if (cleanReq !== out.request) out = { ...out, request: cleanReq }
  }

  for (const sysKey of ['systemInstruction', 'system_instruction']) {
    if (out[sysKey] != null) {
      const res = applyTransportHygieneToSystemField(out[sysKey], appliedRules)
      if (res.changed) {
        out = { ...out, [sysKey]: res.value }
        scopesTouched.add('system')
      }
    }
  }

  if (includeContents && Array.isArray(out.contents)) {
    let anyChanged = false
    const nextContents = out.contents.map((turn) => {
      if (!isPlainObj(turn) || !Array.isArray(turn.parts)) return turn
      let turnChanged = false
      const nextParts = turn.parts.map((part) => {
        if (!isPlainObj(part) || hasSignedThoughtField(part)) return part
        if (typeof part.text === 'string') {
          const clean = stripIllegalControlChars(part.text)
          if (clean !== part.text) {
            turnChanged = true
            appliedRules.add('transport_control_chars')
            return { ...part, text: clean }
          }
          return part
        }
        const frKey = isPlainObj(part.functionResponse)
          ? 'functionResponse'
          : isPlainObj(part.function_response)
            ? 'function_response'
            : null
        if (frKey && part[frKey].response != null) {
          const cleanResp = sanitizeJsonControlCharsDeep(part[frKey].response)
          if (cleanResp !== part[frKey].response) {
            turnChanged = true
            appliedRules.add('transport_control_chars')
            return { ...part, [frKey]: { ...part[frKey], response: cleanResp } }
          }
        }
        return part
      })
      if (!turnChanged) return turn
      anyChanged = true
      return { ...turn, parts: nextParts }
    })
    if (anyChanged) {
      out = { ...out, contents: nextContents }
      if (mode === 'off') scopesTouched.add('contents_hygiene')
    }
  }

  if (includeTools && Array.isArray(out.tools)) {
    let anyChanged = false
    const nextTools = out.tools.map((entry) => {
      if (!isPlainObj(entry)) return entry
      let nextEntry = entry
      for (const declKey of ['functionDeclarations', 'function_declarations']) {
        if (!Array.isArray(nextEntry[declKey])) continue
        let declsChanged = false
        const nextDecls = nextEntry[declKey].map((decl) => {
          if (!isPlainObj(decl) || typeof decl.description !== 'string' || !decl.description) return decl
          const clean = stripIllegalControlChars(decl.description)
          if (clean !== decl.description) {
            declsChanged = true
            appliedRules.add('transport_control_chars')
            return { ...decl, description: clean }
          }
          return decl
        })
        if (declsChanged) {
          anyChanged = true
          nextEntry = { ...nextEntry, [declKey]: nextDecls }
        }
      }
      return nextEntry
    })
    if (anyChanged) {
      out = { ...out, tools: nextTools }
      scopesTouched.add('tools')
    }
  }

  return out
}

function postProcessCragContents(
  contents,
  { escapeSlashes = false, deconflictUserHostTags = false, appliedRules, scopesTouched, tagSpec },
) {
  if (!Array.isArray(contents) || contents.length === 0 || (!escapeSlashes && !deconflictUserHostTags)) {
    return contents
  }
  let anyChanged = false
  const nextContents = contents.map((turn) => {
    if (!isPlainObj(turn) || !Array.isArray(turn.parts)) return turn
    const isUser = !turn.role || turn.role === 'user'
    if (!isUser) return turn
    let turnChanged = false
    const nextParts = turn.parts.map((part) => {
      if (!isPlainObj(part) || isProtectedThoughtPart(part) || typeof part.text !== 'string') return part
      let nextText = part.text
      if (deconflictUserHostTags) {
        const deconflicted = deconflictHostReservedTags(nextText, appliedRules)
        if (deconflicted !== nextText) {
          scopesTouched.add('contents_envelope')
          nextText = deconflicted
        }
      }
      if (escapeSlashes && !isAttachedSystemEnvelopeText(nextText, tagSpec)) {
        nextText = sanitizeAcpUserText(nextText, { escapeSlashes })
      }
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
  return anyChanged ? nextContents : contents
}

function turnSurvivesEmptyPruning(turn, headerOpts) {
  if (!isPlainObj(turn) || !Array.isArray(turn.parts) || turn.parts.length === 0) return false
  const parts = headerOpts.stripBillingHeaders ? dropBillingParts(turn.parts).parts : turn.parts
  for (const part of parts) {
    if (!isPlainObj(part)) continue
    if (isProtectedThoughtPart(part)) return true
    if (typeof part.text !== 'string') return true
    if (!part.text.trim()) continue
    const cleaned = cleanWafHeaderText(part.text, {
      ...headerOpts,
      rewriteAgentGuidelines: false,
      rewriteCodemode: false,
    }).text
    if (!cleaned.trim()) continue
    if (cleaned.includes('[SYSTEM_PROMPT_END]')) {
      const stripped = stripPipelineMarkers(cleaned, {
        selfIdentityBlocks: [],
        stripCtfPolicy: headerOpts.stripCtfPolicy,
        stripBillingHeaders: headerOpts.stripBillingHeaders,
      }).text
      if (!stripped.trim()) continue
    }
    return true
  }
  return false
}

function findFirstSurvivingUserTurnIdx(contents, headerOpts) {
  if (!Array.isArray(contents)) return -1
  for (let i = 0; i < contents.length; i += 1) {
    const turn = contents[i]
    if (!isPlainObj(turn)) continue
    const isUser = !turn.role || turn.role === 'user'
    if (isUser && turnSurvivesEmptyPruning(turn, headerOpts)) return i
  }
  return -1
}

function runCragWafSanitizeGeminiBody(
  body,
  {
    mode,
    preset,
    deconflictHostTags,
    hasSystemInstruction,
    skipContentsSystemWaf = false,
    sanitizeToolsDescription = true,
    cleanUndefined = false,
    initialCodemodeBudget = PI_CODEMODE_SCAN_MAX_CHARS,
    forceAllContentScope = false,
    seenFirstUserBeforeTail = false,
    appliedRules,
    scopesTouched,
    wafConfig = DEFAULT_GEMINI_WAF_SANITIZER_CONFIG,
    respectDataUrlEnv = true,
    customMatchTracker = null,
    prefixCacheKey = '',
    prefixCacheNamespace = 'gemini_waf',
    prefixCachePolicyDigest = '',
    prefixCacheNow = Date.now(),
    prefixCacheLimits = null,
    tagSpec,
  },
) {
  const spec = resolveSystemPromptTagSpec(tagSpec)
  const waf = wafConfig || DEFAULT_GEMINI_WAF_SANITIZER_CONFIG
  const wafEnabled = waf.enabled !== false
  const dataUrlEnabled = waf.data_url_enabled !== undefined ? Boolean(waf.data_url_enabled) : wafEnabled
  const effectiveSanitizeTools = sanitizeToolsDescription && wafEnabled && waf.sanitize_tools_description !== false
  const effectiveDataUrlMode = resolveEffectiveWafDataUrlMode(waf.text_data_url_mode, {
    respectEnv: respectDataUrlEnv,
  })
  const processDataUrls = dataUrlEnabled
    ? {
        mode: effectiveDataUrlMode,
        allowMime: (mime) => isSupportedGeminiInlineBinaryMime(mime, { target: 'antigravity' }),
      }
    : false
  const customRules = wafEnabled ? waf.custom_rules || [] : []

  if (!wafEnabled && mode === 'off') {
    return { body, changed: false, cleanedCount: 0, rulesApplied: [], scopesTouched: [], customMatches: [] }
  }

  if (mode === 'off') {
    const wafRes = sanitizeGeminiPayload(body, {
      cleanUndefined: wafEnabled && cleanUndefined,
      processDataUrls,
      cleanFunctionResponseBilling: wafEnabled && waf.strip_billing_headers !== false && !skipContentsSystemWaf,
      header: {
        stripBillingHeaders: wafEnabled && waf.strip_billing_headers !== false,
        stripSdkIntroLines: false,
        stripCtfPolicy: false,
        rewriteAgentGuidelines: false,
        rewriteCodemode: false,
      },
      sanitizeToolsDescription:
        effectiveSanitizeTools && customRules.some((r) => r.enabled && (r.scope === 'all' || r.scope === 'tools')),
      pruneEmptyParts: true,
      pruneEmptyTurns: true,
      pruneEmptySystemInstruction: true,
      ensureThoughtFirst: true,
      initialCodemodeBudget,
      forceAllContentScope,
      customRules,
      customMatchTracker,
      prefixCacheKey: skipContentsSystemWaf ? '' : prefixCacheKey,
      prefixCacheNamespace,
      prefixCachePolicyDigest,
      prefixCacheNow,
      prefixCacheLimits,
      callbacks: {
        stripPipelineMarkers: false,
        normalizeSemanticDirectives: false,
      },
    })
    mergeRuleIds(appliedRules, wafRes.rulesApplied)
    mergeWafScopes(scopesTouched, wafRes.scopesTouched, { mode, hasContentsWaf: wafRes.contentsWafChanged })
    return wafRes
  }

  const stripCtfPolicy = wafEnabled
    ? resolveEffectiveWafCtfPolicy(waf.strip_ctf_policy, { target: 'antigravity', mode })
    : false
  const headerOpts = wafEnabled
    ? {
        stripBillingHeaders: waf.strip_billing_headers !== false,
        stripSdkIntroLines: true,
        stripCtfPolicy,
        rewriteAgentGuidelines: waf.rewrite_agent_guidelines !== false,
        rewriteCodemode: waf.rewrite_codemode !== false,
      }
    : {
        stripBillingHeaders: false,
        stripSdkIntroLines: false,
        stripCtfPolicy: false,
        rewriteAgentGuidelines: false,
        rewriteCodemode: false,
      }
  const contentsSource = Array.isArray(body?.contents) ? body.contents : body?.request?.contents
  const firstUserTurnIdx = seenFirstUserBeforeTail ? -1 : findFirstSurvivingUserTurnIdx(contentsSource, headerOpts)
  let contentsWafHit = false

  const wafRes = sanitizeGeminiPayload(body, {
    cleanUndefined: wafEnabled && cleanUndefined,
    processDataUrls,
    cleanFunctionResponseBilling: wafEnabled && waf.strip_billing_headers !== false && !skipContentsSystemWaf,
    header: headerOpts,
    sanitizeToolsDescription: effectiveSanitizeTools,
    pruneEmptyParts: true,
    pruneEmptyTurns: true,
    pruneEmptySystemInstruction: true,
    ensureThoughtFirst: true,
    initialCodemodeBudget,
    forceAllContentScope,
    customRules,
    customMatchTracker,
    prefixCacheKey: skipContentsSystemWaf ? '' : prefixCacheKey,
    prefixCacheNamespace,
    prefixCachePolicyDigest,
    prefixCacheNow,
    prefixCacheLimits,
    callbacks: {
      normalizeClientIdentity: (text, ctx) => {
        if (ctx.location === 'contents' && skipContentsSystemWaf) return text
        if (ctx.location === 'contents' && ctx.isPrecedingUserTurn && hasSystemEnvelopeTag(text)) return text
        return normalizeClientIdentityForCrag(text, appliedRules)
      },
      stripPipelineMarkers: wafEnabled
        ? (text, ctx) => {
            if (ctx.location === 'contents' && skipContentsSystemWaf) return text
            return stripPipelineMarkers(text, {
              selfIdentityBlocks: [],
              stripCtfPolicy,
              stripBillingHeaders: waf.strip_billing_headers !== false,
            })
          }
        : false,
      normalizeSemanticDirectives:
        wafEnabled && waf.rewrite_agent_guidelines !== false
          ? (text, ctx) => {
              if (ctx.location === 'contents' && skipContentsSystemWaf) return text
              return normalizeSemanticDirectives(text)
            }
          : false,
      normalizeSystemIdentity: (text, ctx) => {
        if (ctx.location === 'contents' && skipContentsSystemWaf) return text
        if (ctx.location === 'contents' && isAttachedSystemEnvelopeText(text, spec)) {
          const attachedRes = cleanStandaloneAttachedSystemEnvelope(text, {
            mode,
            preset,
            appliedRules,
            codemodeBudgetRef: { remaining: 0 },
            wafConfig: waf,
            customRules,
            tagSpec: spec,
          })
          if (attachedRes.touchedEnvelope) scopesTouched.add('contents_envelope')
          if (attachedRes.wafHit) contentsWafHit = true
          return attachedRes.text
        }
        if (ctx.location === 'contents' && ctx.scope === PART_SCOPE.SYSTEM) {
          if (ctx.isPrecedingUserTurn && hasSystemEnvelopeTag(text)) {
            let current = text
            const anchoredRules = new Set()
            const anchoredRes = normalizeAnchoredRegions(current, {
              stripPipelineMarkers: !wafEnabled
                ? null
                : (inner) =>
                    stripPipelineMarkers(inner, {
                      selfIdentityBlocks: [],
                      stripCtfPolicy,
                      stripBillingHeaders: waf.strip_billing_headers !== false,
                    }),
              normalizeSemanticDirectives:
                !wafEnabled || waf.rewrite_agent_guidelines === false
                  ? null
                  : (inner) => normalizeSemanticDirectives(inner),
              normalizeSystemIdentity: (inner) =>
                applyCragSystemIdentityAndRules(inner, {
                  mode,
                  preset,
                  deconflictHostTags: false,
                  appliedRules: anchoredRules,
                  wafEnabled,
                  rewriteAgentGuidelines: wafEnabled && waf.rewrite_agent_guidelines !== false,
                  unwrapSystemReminder: false,
                }),
            })
            if (anchoredRes.changed) {
              mergeRuleIds(appliedRules, anchoredRes.rulesApplied)
              mergeRuleIds(appliedRules, anchoredRules)
              if (hasWafRuleId(anchoredRes.rulesApplied) || hasWafRuleId(anchoredRules)) contentsWafHit = true
              scopesTouched.add('contents_envelope')
              current = anchoredRes.text
            }
            return normalizeContentPartText(current, {
              isFirstUserNoSystem: false,
              mode,
              preset,
              appliedRules,
              scopesTouched,
              escapeSlashes: false,
              wafConfig: waf,
              skipContentsSystemWaf,
              isPrecedingUserTurn: true,
              tagSpec: spec,
            })
          }
        }
        const localRules = ctx.location === 'contents' ? new Set() : appliedRules
        const next = applyCragSystemIdentityAndRules(text, {
          mode,
          preset,
          deconflictHostTags: ctx.location === 'systemInstruction' && deconflictHostTags,
          appliedRules: localRules,
          wafEnabled,
          rewriteAgentGuidelines: wafEnabled && waf.rewrite_agent_guidelines !== false,
          unwrapSystemReminder: ctx.scope !== PART_SCOPE.ANCHORED,
        })
        if (ctx.location === 'contents') {
          if (localRules.size > 0) {
            mergeRuleIds(appliedRules, localRules)
            if (hasWafRuleId(localRules)) contentsWafHit = true
          }
          if (next !== text) {
            scopesTouched.add('contents_envelope')
          }
        }
        return next
      },
      normalizeContentPart: (text, ctx) => {
        if (!ctx.isUser) return text
        const isFirstUserNoSystem = !hasSystemInstruction && firstUserTurnIdx >= 0 && ctx.turnIdx === firstUserTurnIdx
        return normalizeContentPartText(text, {
          isFirstUserNoSystem,
          mode,
          preset,
          appliedRules,
          scopesTouched,
          escapeSlashes: false,
          wafConfig: waf,
          skipContentsSystemWaf,
          isPrecedingUserTurn: Boolean(ctx.isPrecedingUserTurn),
          tagSpec: spec,
        })
      },
      // Keep distinct branded identity declarations in separate `systemInstruction.parts`.
      dedupeSystemIdentity: null,
      rewriteToolDescription: (desc) =>
        applyCragSystemIdentityAndRules(desc, {
          mode,
          preset,
          deconflictHostTags: false,
          appliedRules,
          wafEnabled,
          rewriteAgentGuidelines: wafEnabled && waf.rewrite_agent_guidelines !== false,
          unwrapSystemReminder: true,
        }),
    },
  })
  let finalBody = wafRes.body
  if (effectiveSanitizeTools && mode !== 'off' && !wafRes.prefixCache?.tools_hit) {
    const schemaCodemodeBudgetRef = { remaining: PI_CODEMODE_SCAN_MAX_CHARS }
    const cleanSchemaDesc = (desc) => {
      if (typeof desc !== 'string' || !desc) return desc
      let next = desc
      const headerRes = cleanWafHeaderText(next, {
        ...headerOpts,
        codemodeBudgetRef: schemaCodemodeBudgetRef,
      })
      if (headerRes.changed) {
        next = headerRes.text
        mergeRuleIds(appliedRules, headerRes.rulesApplied)
      }
      return applyCragSystemIdentityAndRules(next, {
        mode,
        preset,
        deconflictHostTags: false,
        appliedRules,
        wafEnabled,
        rewriteAgentGuidelines: wafEnabled && waf.rewrite_agent_guidelines !== false,
        unwrapSystemReminder: true,
      })
    }
    const cleanToolsSchemasInTarget = (targetObj) => {
      if (!isPlainObj(targetObj) || !Array.isArray(targetObj.tools)) return targetObj
      let toolsChanged = false
      const nextTools = targetObj.tools.map((tool) => {
        if (!isPlainObj(tool)) return tool
        let nextTool = tool
        for (const declKey of ['functionDeclarations', 'function_declarations']) {
          const decls = nextTool[declKey]
          if (!Array.isArray(decls)) continue
          let declsChanged = false
          const nextDecls = decls.map((decl) => {
            if (!isPlainObj(decl)) return decl
            let nextDecl = decl
            let declChanged = false
            for (const schemaKey of ['parameters', 'parametersJsonSchema', 'parameters_json_schema']) {
              if (!isPlainObj(nextDecl[schemaKey])) continue
              const cleanedSchema = sanitizeToolSchemaPropertyDescriptions(nextDecl[schemaKey], cleanSchemaDesc)
              if (cleanedSchema !== nextDecl[schemaKey]) {
                nextDecl = { ...nextDecl, [schemaKey]: cleanedSchema }
                declChanged = true
              }
            }
            if (declChanged) declsChanged = true
            return nextDecl
          })
          if (declsChanged) {
            toolsChanged = true
            nextTool = { ...nextTool, [declKey]: nextDecls }
          }
        }
        return nextTool
      })
      if (!toolsChanged) return targetObj
      scopesTouched.add('tools')
      return { ...targetObj, tools: nextTools }
    }
    if (isPlainObj(finalBody?.request)) {
      const cleanedInner = cleanToolsSchemasInTarget(finalBody.request)
      if (cleanedInner !== finalBody.request) finalBody = { ...finalBody, request: cleanedInner }
    }
    finalBody = cleanToolsSchemasInTarget(finalBody)
  }
  mergeRuleIds(appliedRules, wafRes.rulesApplied)
  mergeWafScopes(scopesTouched, wafRes.scopesTouched, {
    mode,
    hasContentsWaf: wafRes.contentsWafChanged || contentsWafHit,
  })
  return finalBody === wafRes.body ? wafRes : { ...wafRes, body: finalBody, changed: true }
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
 *   optional `globalPrompt`, inbound system-prompt policy (`strict_pure` / `keyword_replace` / `agy_cli_strip`),
 *   transport hygiene, and 3-track WAF 429 sanitization with injected CLI/persona/brand callbacks
 *   across `systemInstruction`, `contents`, and `tools[].description` (plus nested schema parameter descriptions),
 *   plus `official_full` host-tag de-confliction.
 * - `target !== 'antigravity'` (Direct Gemini API Key): 100% exempt from WAF 429 and prompt normalization —
 *   returns the payload byte-identically without running `sanitizeGeminiPayload`, custom rules, transport hygiene,
 *   or injecting Antigravity official identity copy or `system_prompt_mode`.
 *
 * Returns `{ body, report }` where `report` contains strictly sanitized telemetry metadata.
 */
function hasWireDataUrlSuspectInValue(val) {
  if (typeof val === 'string') {
    return val.length >= 64 && val.includes('data:') && /base64,/i.test(val)
  }
  if (!val || typeof val !== 'object') return false
  if (Array.isArray(val)) {
    for (let i = 0; i < val.length; i += 1) {
      if (hasWireDataUrlSuspectInValue(val[i])) return true
    }
    return false
  }
  for (const [k, v] of Object.entries(val)) {
    if (k === 'data' || k === 'cache_control') continue
    if (hasWireDataUrlSuspectInValue(v)) return true
  }
  return false
}

function findGeminiFirstModelIdx(contents) {
  if (!Array.isArray(contents)) return 0
  for (let i = 0; i < contents.length; i += 1) {
    const r = typeof contents[i]?.role === 'string' ? contents[i].role.toLowerCase() : ''
    if (r === 'model' || r === 'assistant') return i
  }
  return contents.length
}

export function normalizeGeminiOutboundPrompt(
  body,
  {
    target = 'antigravity',
    policy = {},
    headers = {},
    escapeSlashes = true,
    omitSystemPromptMode = false,
    respectDataUrlEnv = true,
    customMatchTracker = null,
    isCompact = false,
    acpOverrides = null,
    targetProtocolCapabilities = null,
    prefixCacheKey = '',
    prefixCacheNow = Date.now(),
    prefixCacheLimits = null,
  } = {},
) {
  if (!body || typeof body !== 'object' || Array.isArray(body)) {
    return { body, report: null }
  }

  const cliFamily = detectCliFamily({
    headers,
    systemText: extractBodySystemSample(body),
    firstUserText: extractFirstUserSample(body),
  })

  // Direct Gemini API Key channel: 100% exempt from WAF 429 & prompt normalization.
  // Never runs sanitizeGeminiPayload / custom rules / transport hygiene, and never injects
  // Antigravity official identity copy or `system_prompt_mode`.
  if (target !== 'antigravity') {
    return {
      body,
      report: {
        profile: 'gemini_api',
        mode: 'exempt',
        cli_family: cliFamily,
        changed: false,
        rules_applied: [],
        scopes_touched: [],
        chars_delta: 0,
      },
    }
  }

  const appliedRules = new Set()
  const scopesTouched = new Set()
  const charsBefore = measureTextBytes(body)
  const preset = normalizeCragGeminiPersonaPreset(policy?.preset)
  const isZeroPreset = preset === 'zero'
  const rawWafConfig = normalizeGeminiWafSanitizerConfig(policy?.wafSanitizer ?? policy?.waf_sanitizer)
  const rawWafEnabled = rawWafConfig.enabled !== false
  // Pure Google zero-injection: ALL system prompts (global + caller) go directly into the custom
  // agent system prompt (`systemInstruction`), ignoring `strict_pure` / `keyword_replace` and
  // `contents` placement while ALWAYS enforcing WAF third-party brand scrubbing.
  // Preserve non-identity image/DataURL behavior identically to `official_full`.
  const wafConfig = isZeroPreset
    ? {
        ...rawWafConfig,
        enabled: true,
        rewrite_agent_guidelines: true,
        ...(!rawWafEnabled ? { text_data_url_mode: 'keep', data_url_enabled: false } : {}),
      }
    : rawWafConfig

  const rawMode = normalizePromptNormalizationMode(policy?.normalization)
  const mode = isZeroPreset && rawMode === 'off' ? 'auto' : rawMode
  const inboundSystemMode = isZeroPreset
    ? 'default'
    : normalizeCragGeminiInboundSystemMode(policy?.inboundSystemMode ?? policy?.craggemini_inbound_system_mode)
  const rawSystemPlacement = normalizeCragGeminiSystemPlacement(
    policy?.systemPlacement ?? policy?.craggemini_system_placement,
  )
  const supportsAcpCustomAgent = Boolean(
    targetProtocolCapabilities?.acp_custom_agent_v1 || policy?.acpCustomAgentV1 || policy?.acp_custom_agent_v1,
  )
  const systemPlacementRequested = isZeroPreset ? 'system_prompt_append' : rawSystemPlacement
  const effectivePolicy = isZeroPreset
    ? {
        ...policy,
        inboundSystemMode: 'default',
        craggemini_inbound_system_mode: 'default',
        systemPlacement: 'system_prompt_append',
        craggemini_system_placement: 'system_prompt_append',
      }
    : policy
  const systemPromptTagSpec = buildSystemPromptTagSpec(policy?.systemPromptTag ?? policy?.craggemini_system_prompt_tag)
  const effectiveAcpPolicy = resolveEffectiveAgyAcpPolicy({
    routingOverrides: acpOverrides,
    targetProtocolCapabilities,
  })
  const maxAttachedPromptBytes =
    Number.isInteger(policy?.maxAcpPromptTextBytes) && policy.maxAcpPromptTextBytes > 0
      ? policy.maxAcpPromptTextBytes
      : effectiveAcpPolicy.maxAcpPromptTextBytes
  const globalPrompt =
    typeof policy?.globalPrompt === 'string' ? stripIllegalControlChars(policy.globalPrompt).trim() : ''

  const undefCleaned = rawWafEnabled ? deepCleanUndefined(body, 0) : body
  if (undefCleaned !== body) {
    appliedRules.add('waf_deep_clean_undefined')
    scopesTouched.add('undefined')
  }

  const out = { ...undefCleaned }
  const deconflictHostTags = preset === 'official_full' || omitSystemPromptMode === true
  const deconflictCallerHostTags = deconflictHostTags || systemPlacementRequested === 'contents'
  const systemOpts = {
    mode,
    preset,
    deconflictHostTags,
    appliedRules,
    wafConfig,
  }
  const effectiveIsCompact = Boolean(isCompact) || hasCompactRequestHeader(headers) || isCompactInboundPayload(out)
  const hasLeadingAttachedInTurn1 = hasAttachedSystemBlockInTurn1('gemini', out, systemPromptTagSpec)

  let systemChanged = false
  if (Object.hasOwn(out, 'system_instruction')) {
    if (out.systemInstruction === undefined) {
      out.systemInstruction = out.system_instruction
    }
    delete out.system_instruction
    systemChanged = true
  }
  if (stripForeignTopLevelSystemKeys(out, 'gemini').length > 0) {
    systemChanged = true
  }

  const preNormGlobalBase = globalPrompt
    ? normalizeSystemText(globalPrompt, {
        ...systemOpts,
        appliedRules: new Set(),
      }).trim()
    : ''
  const rawInboundSystem = extractSystemText(out.systemInstruction ?? out.system_instruction)
  const callerRaw = splitLeadingGlobalPrompt(rawInboundSystem, globalPrompt, preNormGlobalBase)
  const hadTopLevelInboundSystem = Boolean(callerRaw && callerRaw.trim())
  const hadInboundSystem = hadTopLevelInboundSystem || hasLeadingAttachedInTurn1
  const inboundPolicyResult = applyCragGeminiInboundSystemPolicy(callerRaw, effectivePolicy, { headers })
  const isAgyCliStrip = inboundPolicyResult.mode === 'agy_cli_strip'
  const stripInboundSystem = inboundPolicyResult.mode === 'strict_pure' || isAgyCliStrip
  if (inboundPolicyResult.changed || inboundPolicyResult.stripped) {
    systemChanged = true
    if (inboundPolicyResult.mode === 'agy_cli_strip') {
      appliedRules.add('inbound_system_agy_cli_strip')
    } else if (inboundPolicyResult.mode === 'strict_pure') {
      appliedRules.add('inbound_system_strict_pure')
    } else if (inboundPolicyResult.mode === 'keyword_replace') {
      appliedRules.add('inbound_system_keyword_replace')
      for (const rid of inboundPolicyResult.appliedRuleIds) appliedRules.add(`system_rule:${rid}`)
    }
  }
  const callerPolicyText = inboundPolicyResult.text

  if (systemPlacementRequested !== 'contents') {
    if (globalPrompt) {
      const merged = prependGlobalPromptIdempotent(callerPolicyText, globalPrompt, systemOpts)
      if (merged.trim()) {
        out.systemInstruction = { parts: [{ text: merged }] }
        delete out.system_instruction
      } else {
        delete out.systemInstruction
        delete out.system_instruction
      }
      systemChanged = true
    } else if (stripInboundSystem) {
      if (out.systemInstruction != null || out.system_instruction != null) {
        delete out.systemInstruction
        delete out.system_instruction
        systemChanged = true
      }
    } else if (inboundPolicyResult.changed) {
      if (callerPolicyText.trim()) {
        out.systemInstruction = { parts: [{ text: callerPolicyText }] }
        delete out.system_instruction
      } else {
        delete out.systemInstruction
        delete out.system_instruction
      }
      systemChanged = true
    }
  }
  if (stripInboundSystem && Array.isArray(out.contents)) {
    const filteredContents = out.contents.filter((entry) => {
      const r = typeof entry?.role === 'string' ? entry.role.toLowerCase() : ''
      return r !== 'system' && r !== 'developer'
    })
    if (filteredContents.length !== out.contents.length) {
      out.contents = filteredContents
      systemChanged = true
      appliedRules.add(
        inboundPolicyResult.mode === 'agy_cli_strip' ? 'inbound_system_agy_cli_strip' : 'inbound_system_strict_pure',
      )
    }
  }
  if (systemChanged) scopesTouched.add('system')

  const hasSystemInstruction = hadInboundSystem

  const runIrSystemWafText = (rawText, deconflictTags, { sysRules, sysScopes, sysTracker, initialCodemode }) => {
    if (!rawText || !rawText.trim()) return { text: '', codemode: initialCodemode }
    const hygSys = applyTransportHygieneToGeminiPayload(
      { systemInstruction: { parts: [{ text: rawText }] } },
      { appliedRules: sysRules, scopesTouched: sysScopes, mode, includeContents: false, includeTools: false },
    )
    const wafSys = runCragWafSanitizeGeminiBody(hygSys, {
      mode,
      preset,
      deconflictHostTags: deconflictTags,
      hasSystemInstruction,
      skipContentsSystemWaf: isAgyCliStrip,
      sanitizeToolsDescription: false,
      cleanUndefined: false,
      initialCodemodeBudget: initialCodemode,
      appliedRules: sysRules,
      scopesTouched: sysScopes,
      wafConfig,
      respectDataUrlEnv,
      customMatchTracker: sysTracker,
      tagSpec: systemPromptTagSpec,
    })
    return {
      text: extractSystemText(wafSys.body.systemInstruction),
      codemode: wafSys.finalCodemodeRemaining ?? initialCodemode,
    }
  }

  const activeIrCacheKey =
    !isAgyCliStrip &&
    typeof prefixCacheKey === 'string' &&
    prefixCacheKey.trim() &&
    undefCleaned === body &&
    !isPlainObj(out.request) &&
    !hasWireDataUrlSuspectInValue(out)
      ? prefixCacheKey.trim()
      : ''

  if (activeIrCacheKey) {
    const irPolicyDigest = computePolicyDigest({
      mode,
      preset,
      deconflictHostTags,
      escapeSlashes,
      omitSystemPromptMode,
      globalPrompt,
      inboundSystemMode,
      systemPlacement: systemPlacementRequested,
      maxAttachedPromptBytes,
      isCompact: effectiveIsCompact,
      hadInboundSystem,
      hasLeadingAttachedInTurn1,
      systemPromptRules: policy?.systemPromptRules ?? policy?.craggemini_system_prompt_rules ?? [],
      wafConfig,
    })
    const rawSysField = out.systemInstruction ?? out.system_instruction
    const systemDigest =
      callerRaw || globalPrompt
        ? computeSegmentDigest({
            rawInboundSystem,
            callerPolicyText,
            globalPrompt,
            systemPlacementRequested,
          })
        : null
    const rawTools = Array.isArray(out.tools) ? out.tools : null
    const toolsDigest = rawTools ? computeSegmentDigest(rawTools) : null
    const rawContents = Array.isArray(out.contents) ? out.contents : null
    const firstModel = rawContents ? findGeminiFirstModelIdx(rawContents) : 0
    const isFrozen = Boolean(rawContents && firstModel < rawContents.length)
    const turnDigests = isFrozen ? rawContents.map((t) => computeSegmentDigest(t)) : []

    const prepared = prepareSanitizerPrefix('gemini_ir', activeIrCacheKey, {
      systemDigest,
      toolsDigest,
      turnDigests,
      policyDigest: irPolicyDigest,
      initialState: { codemodeRemaining: PI_CODEMODE_SCAN_MAX_CHARS },
      now: prefixCacheNow,
      limits: prefixCacheLimits,
    })

    let runningCodemode = PI_CODEMODE_SCAN_MAX_CHARS
    let finalOut = { ...out }
    let sysHit = false
    let toolsHit = false
    let cleanedCallerSystem = ''
    let cleanedGlobalPrompt = ''

    // 1. SystemInstruction segment
    if (prepared?.systemHit && systemDigest) {
      sysHit = true
      const hit = prepared.systemHit
      if (hit.mode === 'override') {
        if (hit.sanitized?.deleted) {
          delete finalOut.systemInstruction
          delete finalOut.system_instruction
        } else {
          finalOut.systemInstruction = hit.sanitized?.val
          delete finalOut.system_instruction
        }
      }
      cleanedCallerSystem = hit.stateAfter?.callerText ?? ''
      cleanedGlobalPrompt = hit.stateAfter?.globalText ?? ''
      mergeRuleIds(appliedRules, hit.rulesApplied)
      for (const s of hit.scopesTouched || []) scopesTouched.add(s)
      if (customMatchTracker) replayCachedSegmentTelemetry(hit, { customMatchTracker })
      runningCodemode = hit.stateAfter?.codemodeRemaining ?? runningCodemode
      prepared.commitBuilder.setSystem(hit)
    } else if (systemDigest) {
      const sysRules = new Set()
      const sysScopes = new Set()
      const sysTracker = customMatchTracker ? createCustomMatchTracker() : null
      if (systemPlacementRequested === 'contents') {
        const gRes = runIrSystemWafText(globalPrompt, deconflictHostTags, {
          sysRules,
          sysScopes,
          sysTracker,
          initialCodemode: runningCodemode,
        })
        runningCodemode = gRes.codemode
        const cRes = runIrSystemWafText(callerPolicyText, deconflictCallerHostTags, {
          sysRules,
          sysScopes,
          sysTracker,
          initialCodemode: runningCodemode,
        })
        runningCodemode = cRes.codemode
        cleanedGlobalPrompt = gRes.text.trim()
        cleanedCallerSystem = cRes.text.trim()
        const mergedTop = mergeGlobalAndCallerSystemText(cleanedCallerSystem, cleanedGlobalPrompt)
        if (mergedTop) {
          finalOut.systemInstruction = { parts: [{ text: mergedTop }] }
        } else {
          delete finalOut.systemInstruction
        }
        delete finalOut.system_instruction
      } else if (rawSysField !== undefined) {
        const hygSys = applyTransportHygieneToGeminiPayload(
          { systemInstruction: rawSysField },
          { appliedRules: sysRules, scopesTouched: sysScopes, mode, includeContents: false, includeTools: false },
        )
        const wafSys = runCragWafSanitizeGeminiBody(hygSys, {
          mode,
          preset,
          deconflictHostTags,
          hasSystemInstruction,
          skipContentsSystemWaf: isAgyCliStrip,
          sanitizeToolsDescription: false,
          cleanUndefined: false,
          initialCodemodeBudget: runningCodemode,
          appliedRules: sysRules,
          scopesTouched: sysScopes,
          wafConfig,
          respectDataUrlEnv,
          customMatchTracker: sysTracker,
          tagSpec: systemPromptTagSpec,
        })
        runningCodemode = wafSys.finalCodemodeRemaining ?? runningCodemode
        if (wafSys.body.systemInstruction !== undefined) {
          finalOut.systemInstruction = wafSys.body.systemInstruction
          delete finalOut.system_instruction
        } else {
          delete finalOut.systemInstruction
          delete finalOut.system_instruction
        }
        const topText = extractSystemText(finalOut.systemInstruction)
        cleanedCallerSystem = callerPolicyText.trim() ? topText : ''
        cleanedGlobalPrompt = globalPrompt && !callerPolicyText.trim() ? topText : ''
      }
      mergeRuleIds(appliedRules, sysRules)
      for (const s of sysScopes) scopesTouched.add(s)
      if (sysTracker && customMatchTracker) {
        replayCachedSegmentTelemetry({ customMatches: finalizeCustomMatches(sysTracker) }, { customMatchTracker })
      }
      if (prepared) {
        const sysRec = buildSegmentRecord({
          rawDigest: systemDigest,
          rawValue: { rawInboundSystem, callerPolicyText, globalPrompt, systemPlacementRequested },
          sanitizedValue:
            finalOut.systemInstruction !== undefined ? { val: finalOut.systemInstruction } : { deleted: true },
          changed: true,
          stateIn: { codemodeRemaining: PI_CODEMODE_SCAN_MAX_CHARS },
          stateAfter: {
            codemodeRemaining: runningCodemode,
            callerText: cleanedCallerSystem,
            globalText: cleanedGlobalPrompt,
          },
          rulesApplied: sysRules,
          scopesTouched: sysScopes,
          customMatches: finalizeCustomMatches(sysTracker),
          maxEntryBytes: prepared.commitBuilder.maxEntryBytes,
        })
        prepared.commitBuilder.setSystem(sysRec)
      }
    }

    // 2. Contents segment (prefix reuse + tail scan)
    let turnsReused = 0
    let turnsScanned = rawContents ? rawContents.length : 0
    if (rawContents) {
      const turnMatch =
        isFrozen && prepared
          ? prepared.resolveTurnPrefix({ codemodeRemaining: runningCodemode })
          : { matchedTurnCount: 0, matchedTurns: [] }
      let effectiveMatched = turnMatch.matchedTurnCount
      if (effectiveMatched > 0 && effectiveMatched < firstModel) effectiveMatched = 0
      turnsReused = effectiveMatched
      turnsScanned = rawContents.length - effectiveMatched

      const nextContents = []
      let seenUserBeforeTail = false
      for (let ti = 0; ti < effectiveMatched; ti += 1) {
        const rec = turnMatch.matchedTurns[ti]
        const rt = rawContents[ti]
        if (!rt?.role || rt.role === 'user') seenUserBeforeTail = true
        nextContents.push(materializeCachedSegment(rec, rt))
        mergeRuleIds(appliedRules, rec.rulesApplied)
        for (const s of rec.scopesTouched || []) scopesTouched.add(s)
        if (customMatchTracker) replayCachedSegmentTelemetry(rec, { customMatchTracker })
        runningCodemode = rec.stateAfter?.codemodeRemaining ?? runningCodemode
        prepared.commitBuilder.addTurn(rec)
      }

      if (effectiveMatched === 0 && firstModel > 0) {
        const leadSlice = rawContents.slice(0, firstModel)
        const leadStateIn = { codemodeRemaining: runningCodemode }
        const leadRules = new Set()
        const leadScopes = new Set()
        const leadTracker = customMatchTracker ? createCustomMatchTracker() : null
        const hygLead = applyTransportHygieneToGeminiPayload(
          { contents: leadSlice },
          { appliedRules: leadRules, scopesTouched: leadScopes, mode, includeContents: true, includeTools: false },
        )
        const wafLead = runCragWafSanitizeGeminiBody(hygLead, {
          mode,
          preset,
          deconflictHostTags,
          hasSystemInstruction,
          skipContentsSystemWaf: isAgyCliStrip,
          sanitizeToolsDescription: false,
          cleanUndefined: false,
          initialCodemodeBudget: runningCodemode,
          appliedRules: leadRules,
          scopesTouched: leadScopes,
          wafConfig,
          respectDataUrlEnv,
          customMatchTracker: leadTracker,
          tagSpec: systemPromptTagSpec,
        })
        const postLead = postProcessCragContents(wafLead.body.contents || [], {
          escapeSlashes,
          deconflictUserHostTags: false,
          appliedRules: leadRules,
          scopesTouched: leadScopes,
          tagSpec: systemPromptTagSpec,
        })
        mergeRuleIds(appliedRules, leadRules)
        for (const s of leadScopes) scopesTouched.add(s)
        if (leadTracker && customMatchTracker) {
          replayCachedSegmentTelemetry({ customMatches: finalizeCustomMatches(leadTracker) }, { customMatchTracker })
        }
        for (const t of postLead) nextContents.push(t)
        for (const lt of leadSlice) if (!lt?.role || lt.role === 'user') seenUserBeforeTail = true
        const nextBudget = wafLead.finalCodemodeRemaining ?? runningCodemode
        if (isFrozen && prepared) {
          if (postLead.length === leadSlice.length) {
            for (let li = 0; li < leadSlice.length; li += 1) {
              const isLastLead = li === leadSlice.length - 1
              const leadRec = buildSegmentRecord({
                rawDigest: turnDigests[li],
                rawValue: leadSlice[li],
                sanitizedValue: postLead[li],
                changed: postLead[li] !== leadSlice[li],
                stateIn: leadStateIn,
                stateAfter: isLastLead ? { codemodeRemaining: nextBudget } : leadStateIn,
                rulesApplied: isLastLead ? leadRules : [],
                scopesTouched: isLastLead ? leadScopes : [],
                customMatches: isLastLead ? finalizeCustomMatches(leadTracker) : [],
                maxEntryBytes: prepared.commitBuilder.maxEntryBytes,
              })
              prepared.commitBuilder.addTurn(leadRec)
            }
          } else {
            prepared.commitBuilder.stopTurns()
          }
        }
        runningCodemode = nextBudget
      }

      const tailStart = effectiveMatched > 0 ? effectiveMatched : firstModel
      for (let ti = tailStart; ti < rawContents.length; ti += 1) {
        const rawTurn = rawContents[ti]
        const tStateIn = { codemodeRemaining: runningCodemode }
        const tRules = new Set()
        const tScopes = new Set()
        const tTracker = customMatchTracker ? createCustomMatchTracker() : null
        const hygT = applyTransportHygieneToGeminiPayload(
          { contents: [rawTurn] },
          { appliedRules: tRules, scopesTouched: tScopes, mode, includeContents: true, includeTools: false },
        )
        const wafT = runCragWafSanitizeGeminiBody(hygT, {
          mode,
          preset,
          deconflictHostTags,
          hasSystemInstruction,
          skipContentsSystemWaf: isAgyCliStrip,
          sanitizeToolsDescription: false,
          cleanUndefined: false,
          initialCodemodeBudget: runningCodemode,
          forceAllContentScope: true,
          seenFirstUserBeforeTail: seenUserBeforeTail,
          appliedRules: tRules,
          scopesTouched: tScopes,
          wafConfig,
          respectDataUrlEnv,
          customMatchTracker: tTracker,
          tagSpec: systemPromptTagSpec,
        })
        if (!rawTurn?.role || rawTurn.role === 'user') seenUserBeforeTail = true
        runningCodemode = wafT.finalCodemodeRemaining ?? runningCodemode
        const postT = postProcessCragContents(wafT.body.contents || [], {
          escapeSlashes,
          deconflictUserHostTags: false,
          appliedRules: tRules,
          scopesTouched: tScopes,
          tagSpec: systemPromptTagSpec,
        })
        mergeRuleIds(appliedRules, tRules)
        for (const s of tScopes) scopesTouched.add(s)
        if (tTracker && customMatchTracker) {
          replayCachedSegmentTelemetry({ customMatches: finalizeCustomMatches(tTracker) }, { customMatchTracker })
        }
        for (const pt of postT) nextContents.push(pt)
        if (isFrozen && prepared) {
          if (postT.length === 1) {
            const tRec = buildSegmentRecord({
              rawDigest: turnDigests[ti],
              rawValue: rawTurn,
              sanitizedValue: postT[0],
              changed: postT[0] !== rawTurn,
              stateIn: tStateIn,
              stateAfter: { codemodeRemaining: runningCodemode },
              rulesApplied: tRules,
              scopesTouched: tScopes,
              customMatches: finalizeCustomMatches(tTracker),
              maxEntryBytes: prepared.commitBuilder.maxEntryBytes,
            })
            prepared.commitBuilder.addTurn(tRec)
          } else {
            prepared.commitBuilder.stopTurns()
          }
        }
      }
      prepared?.commitBuilder.recordTurnMetrics(turnsReused, turnsScanned)
      finalOut.contents = nextContents
    }

    // 3. Tools segment
    if (rawTools) {
      if (prepared?.toolsHit) {
        toolsHit = true
        const hit = prepared.toolsHit
        finalOut.tools = materializeCachedSegment(hit, rawTools)
        mergeRuleIds(appliedRules, hit.rulesApplied)
        for (const s of hit.scopesTouched || []) scopesTouched.add(s)
        if (customMatchTracker) replayCachedSegmentTelemetry(hit, { customMatchTracker })
        prepared.commitBuilder.setTools(hit)
      } else {
        const tlRules = new Set()
        const tlScopes = new Set()
        const tlTracker = customMatchTracker ? createCustomMatchTracker() : null
        const hygTl = applyTransportHygieneToGeminiPayload(
          { tools: rawTools },
          { appliedRules: tlRules, scopesTouched: tlScopes, mode, includeContents: false, includeTools: true },
        )
        const wafTl = runCragWafSanitizeGeminiBody(hygTl, {
          mode,
          preset,
          deconflictHostTags,
          hasSystemInstruction,
          skipContentsSystemWaf: isAgyCliStrip,
          sanitizeToolsDescription: true,
          cleanUndefined: false,
          appliedRules: tlRules,
          scopesTouched: tlScopes,
          wafConfig,
          respectDataUrlEnv,
          customMatchTracker: tlTracker,
          tagSpec: systemPromptTagSpec,
        })
        finalOut.tools = wafTl.body.tools
        mergeRuleIds(appliedRules, tlRules)
        for (const s of tlScopes) scopesTouched.add(s)
        if (tlTracker && customMatchTracker) {
          replayCachedSegmentTelemetry({ customMatches: finalizeCustomMatches(tlTracker) }, { customMatchTracker })
        }
        if (prepared) {
          const tlRec = buildSegmentRecord({
            rawDigest: toolsDigest,
            rawValue: rawTools,
            sanitizedValue: finalOut.tools,
            changed: finalOut.tools !== rawTools,
            rulesApplied: tlRules,
            scopesTouched: tlScopes,
            customMatches: finalizeCustomMatches(tlTracker),
            maxEntryBytes: prepared.commitBuilder.maxEntryBytes,
          })
          prepared.commitBuilder.setTools(tlRec)
        }
      }
    }

    const hasRemainingAttachedCached = hasAttachedSystemBlockInTurn1('gemini', finalOut, systemPromptTagSpec)
    const keepAppendUnchangedCached = systemPlacementRequested !== 'contents' && !stripInboundSystem
    const placementCached = applyPostWafSystemPlacement('gemini', finalOut, {
      systemPlacementRequested,
      inboundSystemMode,
      agyCliAutoStripped: isAgyCliStrip,
      hadInboundSystem,
      hasLeadingAttachedSystem: hasRemainingAttachedCached,
      cleanedCallerSystem,
      cleanedGlobalPrompt,
      preserveTopLevelUntouched: keepAppendUnchangedCached,
      effectiveIsCompact,
      maxAttachedPromptBytes,
      appliedRules,
      scopesTouched,
      tagSpec: systemPromptTagSpec,
    })

    if (omitSystemPromptMode && !(isZeroPreset && supportsAcpCustomAgent)) {
      delete finalOut.system_prompt_mode
      delete finalOut.custom_agent_profile
    } else {
      finalOut.system_prompt_mode = preset
      if (isZeroPreset && supportsAcpCustomAgent) {
        finalOut.custom_agent_profile = resolveCustomAgentProfileForPolicy(policy)
      } else {
        delete finalOut.custom_agent_profile
      }
    }
    const charsAfter = measureTextBytes(finalOut)
    return {
      body: finalOut,
      prefixCommit: prepared ? prepared.commitBuilder.build() : null,
      report: {
        profile: 'craggemini',
        mode,
        preset,
        cli_family: cliFamily,
        changed: scopesTouched.size > 0,
        rules_applied: [...appliedRules],
        scopes_touched: [...scopesTouched],
        chars_delta: charsAfter - charsBefore,
        system_policy_mode: placementCached.systemPolicyMode,
        system_placement_requested: systemPlacementRequested,
        system_placement_effective: placementCached.systemPlacementEffective,
        waf_pipeline_order: 'classify_then_waf_then_place',
        prefix_cache: {
          system_hit: sysHit,
          tools_hit: toolsHit,
          turns_reused: turnsReused,
          turns_scanned: turnsScanned,
        },
      },
    }
  }

  let runningBudget = PI_CODEMODE_SCAN_MAX_CHARS
  let cleanedCallerSystem = ''
  let cleanedGlobalPrompt = ''
  let finalOut
  if (systemPlacementRequested === 'contents') {
    const gRes = runIrSystemWafText(globalPrompt, deconflictHostTags, {
      sysRules: appliedRules,
      sysScopes: scopesTouched,
      sysTracker: customMatchTracker,
      initialCodemode: runningBudget,
    })
    runningBudget = gRes.codemode
    const cRes = runIrSystemWafText(callerPolicyText, deconflictCallerHostTags, {
      sysRules: appliedRules,
      sysScopes: scopesTouched,
      sysTracker: customMatchTracker,
      initialCodemode: runningBudget,
    })
    runningBudget = cRes.codemode
    cleanedGlobalPrompt = gRes.text.trim()
    cleanedCallerSystem = cRes.text.trim()
    const contentsOnly = { ...out }
    delete contentsOnly.systemInstruction
    delete contentsOnly.system_instruction
    const hygiened = applyTransportHygieneToGeminiPayload(contentsOnly, {
      appliedRules,
      scopesTouched,
      mode,
      includeContents: true,
      includeTools: true,
    })
    const wafRes = runCragWafSanitizeGeminiBody(hygiened, {
      mode,
      preset,
      deconflictHostTags,
      hasSystemInstruction,
      skipContentsSystemWaf: isAgyCliStrip,
      sanitizeToolsDescription: true,
      cleanUndefined: false,
      initialCodemodeBudget: runningBudget,
      appliedRules,
      scopesTouched,
      wafConfig,
      respectDataUrlEnv,
      customMatchTracker,
      tagSpec: systemPromptTagSpec,
    })
    finalOut = wafRes.body === hygiened ? contentsOnly : { ...wafRes.body }
  } else {
    const hygiened = applyTransportHygieneToGeminiPayload(out, {
      appliedRules,
      scopesTouched,
      mode,
      includeContents: true,
      includeTools: true,
    })
    const wafRes = runCragWafSanitizeGeminiBody(hygiened, {
      mode,
      preset,
      deconflictHostTags,
      hasSystemInstruction,
      skipContentsSystemWaf: isAgyCliStrip,
      sanitizeToolsDescription: true,
      cleanUndefined: false,
      appliedRules,
      scopesTouched,
      wafConfig,
      respectDataUrlEnv,
      customMatchTracker,
      tagSpec: systemPromptTagSpec,
    })
    finalOut = wafRes.body === out ? { ...out } : { ...wafRes.body }
    const topText = extractSystemText(finalOut.systemInstruction)
    cleanedCallerSystem = callerPolicyText.trim() ? topText : ''
    cleanedGlobalPrompt = globalPrompt && !callerPolicyText.trim() ? topText : ''
  }

  if (Array.isArray(finalOut.contents)) {
    const escapedContents = postProcessCragContents(finalOut.contents, {
      escapeSlashes,
      deconflictUserHostTags: false,
      appliedRules,
      scopesTouched,
      tagSpec: systemPromptTagSpec,
    })
    if (escapedContents !== finalOut.contents) {
      finalOut = { ...finalOut, contents: escapedContents }
    }
  }

  const hasRemainingAttached = hasAttachedSystemBlockInTurn1('gemini', finalOut, systemPromptTagSpec)
  const keepAppendUnchanged = systemPlacementRequested !== 'contents' && !stripInboundSystem
  const placementResult = applyPostWafSystemPlacement('gemini', finalOut, {
    systemPlacementRequested,
    inboundSystemMode,
    agyCliAutoStripped: isAgyCliStrip,
    hadInboundSystem,
    hasLeadingAttachedSystem: hasRemainingAttached,
    cleanedCallerSystem,
    cleanedGlobalPrompt,
    preserveTopLevelUntouched: keepAppendUnchanged,
    effectiveIsCompact,
    maxAttachedPromptBytes,
    appliedRules,
    scopesTouched,
    tagSpec: systemPromptTagSpec,
  })

  if (omitSystemPromptMode && !(isZeroPreset && supportsAcpCustomAgent)) {
    delete finalOut.system_prompt_mode
    delete finalOut.custom_agent_profile
  } else {
    finalOut.system_prompt_mode = preset
    if (isZeroPreset && supportsAcpCustomAgent) {
      finalOut.custom_agent_profile = resolveCustomAgentProfileForPolicy(policy)
    } else {
      delete finalOut.custom_agent_profile
    }
  }
  const charsAfter = measureTextBytes(finalOut)

  return {
    body: finalOut,
    report: {
      profile: 'craggemini',
      mode,
      preset,
      cli_family: cliFamily,
      changed: scopesTouched.size > 0,
      rules_applied: [...appliedRules],
      scopes_touched: [...scopesTouched],
      chars_delta: charsAfter - charsBefore,
      system_policy_mode: placementResult.systemPolicyMode,
      system_placement_requested: systemPlacementRequested,
      system_placement_effective: placementResult.systemPlacementEffective,
      waf_pipeline_order: 'classify_then_waf_then_place',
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
    customMatchTracker: null,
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

function escapeInnerAttachedSystemTags(text, tagSpec) {
  if (typeof text !== 'string' || !text) return text
  const spec = resolveSystemPromptTagSpec(tagSpec)
  spec.tagRe.lastIndex = 0
  return text.replace(spec.tagRe, (_full, slash, tag, attrs) => `<${slash || ''}caller_${tag}${attrs || ''}>`)
}

function isAttachedSystemEnvelopeText(text, tagSpec) {
  if (typeof text !== 'string') return false
  const spec = resolveSystemPromptTagSpec(tagSpec)
  const trimmed = text.trim()
  if (!trimmed.startsWith(spec.open) || !trimmed.endsWith(spec.close)) {
    return false
  }
  const firstClose = trimmed.indexOf(spec.close)
  return firstClose === trimmed.length - spec.close.length
}

function wrapAttachedSystemPromptIdempotent(cleanedCallerSystem, tagSpec) {
  const spec = resolveSystemPromptTagSpec(tagSpec)
  const trimmed = typeof cleanedCallerSystem === 'string' ? cleanedCallerSystem.trim() : ''
  if (!trimmed) return ''
  if (isAttachedSystemEnvelopeText(trimmed, spec)) return trimmed
  const escaped = escapeInnerAttachedSystemTags(trimmed, spec)
  return `${spec.open}\n${escaped}\n${spec.close}`
}

function cleanAttachedEnvelopeInner(
  inner,
  {
    mode = 'auto',
    preset = 'official_full',
    appliedRules,
    codemodeBudgetRef,
    wafConfig,
    customRules = [],
    tagSpec,
  } = {},
) {
  let current = typeof inner === 'string' ? stripIllegalControlChars(inner) : ''
  if (!current.trim()) return ''
  const waf = wafConfig || DEFAULT_GEMINI_WAF_SANITIZER_CONFIG
  const wafEnabled = waf.enabled !== false
  const stripCtfPolicy = wafEnabled
    ? resolveEffectiveWafCtfPolicy(waf.strip_ctf_policy, { target: 'antigravity', mode })
    : false
  if (wafEnabled) {
    const headerRes = cleanWafHeaderText(current, {
      codemodeBudgetRef: codemodeBudgetRef || { remaining: 0 },
      stripBillingHeaders: waf.strip_billing_headers !== false,
      stripSdkIntroLines: mode !== 'off',
      stripCtfPolicy,
      rewriteAgentGuidelines: mode !== 'off' && waf.rewrite_agent_guidelines !== false,
      rewriteCodemode: mode !== 'off' && waf.rewrite_codemode !== false,
    })
    if (headerRes.changed) {
      mergeRuleIds(appliedRules, headerRes.rulesApplied)
      current = headerRes.text
    }
    if (Array.isArray(customRules) && customRules.length > 0 && current) {
      const customRes = applyWafCustomRulesToText(current, customRules, {
        protectFencedCode: true,
        location: 'prompt',
        rulesApplied: appliedRules,
      })
      if (customRes.changed) current = customRes.text
    }
  }
  if (mode !== 'off' && current.trim()) {
    current = normalizeSystemText(current, {
      mode,
      preset,
      deconflictHostTags: true,
      appliedRules,
      codemodeBudgetRef: codemodeBudgetRef || { remaining: 0 },
      preserveLayout: true,
      wafConfig: waf,
    })
  }
  const trimmed = current.trim()
  if (!trimmed) return ''
  return escapeInnerAttachedSystemTags(trimmed, tagSpec)
}

function cleanStandaloneAttachedSystemEnvelope(
  text,
  {
    mode = 'auto',
    preset = 'official_full',
    appliedRules,
    codemodeBudgetRef,
    wafConfig,
    customRules = [],
    tagSpec,
  } = {},
) {
  const spec = resolveSystemPromptTagSpec(tagSpec)
  const localRules = new Set()
  const trimmedOrig = text.trim()
  const inner = trimmedOrig.slice(spec.open.length, -spec.close.length)
  const cleanedInner = cleanAttachedEnvelopeInner(inner, {
    mode,
    preset,
    appliedRules: localRules,
    codemodeBudgetRef,
    wafConfig,
    customRules,
    tagSpec: spec,
  })
  if (localRules.size > 0) mergeRuleIds(appliedRules, localRules)
  const wafHit = localRules.size > 0 && hasWafRuleId(localRules)
  if (!cleanedInner) {
    return { text: '', changed: true, wafHit, touchedEnvelope: true }
  }
  const nextBlock = `${spec.open}\n${cleanedInner}\n${spec.close}`
  const changed = cleanedInner !== inner.trim() || trimmedOrig !== nextBlock
  return {
    text: changed ? nextBlock : text,
    changed,
    wafHit,
    touchedEnvelope: changed || localRules.size > 0,
  }
}

function splitLeadingGlobalPrompt(rawInboundStatic, globalPrompt, cleanedGlobalBase) {
  const raw = typeof rawInboundStatic === 'string' ? rawInboundStatic : ''
  if (!raw.trim() || !globalPrompt) return raw
  const trimmed = raw.trim()
  const candidates = [cleanedGlobalBase, globalPrompt]
    .filter((c) => typeof c === 'string' && c.trim())
    .sort((a, b) => b.length - a.length)
  for (const c of candidates) {
    if (trimmed === c) return ''
    if (trimmed.startsWith(`${c}\n\n`)) return trimmed.slice(c.length + 2)
  }
  return raw
}

function mergeGlobalAndCallerSystemText(cleanedCaller, cleanedGlobal) {
  const c = typeof cleanedCaller === 'string' ? cleanedCaller.trim() : ''
  const g = typeof cleanedGlobal === 'string' ? cleanedGlobal.trim() : ''
  if (!g) return c
  if (!c) return g
  if (c === g || c.startsWith(`${g}\n\n`)) return c
  return `${g}\n\n${c}`
}

function hasCompactRequestHeader(rawHeaders) {
  if (!rawHeaders || typeof rawHeaders !== 'object') return false
  const read = (name) => {
    for (const [k, v] of Object.entries(rawHeaders)) {
      if (String(k).toLowerCase() !== name) continue
      const first = Array.isArray(v) ? v[0] : v
      return typeof first === 'string' ? first.trim() : ''
    }
    return ''
  }
  const flag = (name) => {
    const v = read(name).toLowerCase()
    return v === '1' || v === 'true'
  }
  if (flag('x-craggemini-compact') || flag('x-claude-code-compaction')) return true
  if (read('x-claude-code-request-class').toLowerCase() === 'compaction') return true
  for (const name of ['x-stainless-helper', 'x-stainless-helper-method']) {
    if (read(name).toLowerCase().includes('compaction')) return true
  }
  return false
}

function isCompactSystemPromptText(raw) {
  const identity = "You are Claude Code, Anthropic's official CLI for Claude."
  const summarizer = 'You are a helpful AI assistant tasked with summarizing conversations.'
  let text = String(raw || '').trim()
  if (text.startsWith('x-anthropic-billing-header:')) {
    const idIdx = text.indexOf(identity)
    const nlIdx = text.indexOf('\n')
    text = idIdx >= 0 ? text.slice(idIdx + identity.length) : nlIdx >= 0 ? text.slice(nlIdx + 1) : text
  }
  text = text.trim()
  const stripped = text.startsWith(identity)
    ? text.slice(identity.length).trim()
    : text.startsWith(GOOGLE_ANTIGRAVITY_IDENTITY)
      ? text.slice(GOOGLE_ANTIGRAVITY_IDENTITY.length).trim()
      : text
  if (stripped === summarizer) return true
  const lower = stripped.toLowerCase()
  return (
    lower.startsWith('you are performing a context checkpoint compaction') ||
    lower.includes('create a handoff summary for another llm that will resume the task') ||
    lower.includes('context summarization assistant') ||
    (lower.includes('component that summarizes internal chat history') && lower.includes('<state_snapshot>'))
  )
}

function hasCompactSystemInPayload(body) {
  const checkVal = (val) => {
    if (typeof val === 'string') return isCompactSystemPromptText(val)
    if (Array.isArray(val)) {
      return val.some(
        (b) => isPlainObj(b) && (b.type === 'text' || b.type === 'input_text') && isCompactSystemPromptText(b.text),
      )
    }
    if (isPlainObj(val) && Array.isArray(val.parts)) {
      return val.parts.some((p) => isPlainObj(p) && isCompactSystemPromptText(p.text))
    }
    return false
  }
  if (
    checkVal(body.system) ||
    checkVal(body.systemInstruction) ||
    checkVal(body.system_instruction) ||
    checkVal(body.instructions)
  ) {
    return true
  }
  for (const key of ['messages', 'input']) {
    const arr = body[key]
    if (!Array.isArray(arr)) continue
    for (const item of arr) {
      if (!isPlainObj(item)) break
      if (item.role === 'system' || item.role === 'developer') {
        if (checkVal(item.content)) return true
        continue
      }
      if (key === 'input' && (item.type === 'configuration_update' || item.type === 'additional_tools')) {
        continue
      }
      break
    }
  }
  return false
}

function matchesCompactLastUserPrompt(raw, hasCompactSys) {
  const trimmed = String(raw || '').trim()
  if (!trimmed) return false
  const lowTrimmed = trimmed.toLowerCase()
  if (lowTrimmed.startsWith('<system-reminder>') && lowTrimmed.endsWith('</system-reminder>')) return false
  const text = trimmed.replace(/\r\n/g, '\n')
  if (
    text ===
    'Provide a detailed prompt for continuing our conversation above. Focus on information that would be helpful for continuing the conversation, including what we did, what we are doing, which files we are working on, and what we are going to do next.'
  ) {
    return true
  }
  const lower = text.toLowerCase()
  if (
    lower.startsWith('you are performing a context checkpoint compaction') ||
    lower.startsWith('create a handoff summary for another llm that will resume the task') ||
    lower.startsWith('summarize the conversation above to continue in a new context window') ||
    (lower.includes('context checkpoint compaction') && lower.includes('handoff summary'))
  ) {
    return true
  }
  if (
    (lower.includes('## goal') &&
      lower.includes('## constraints & preferences') &&
      lower.includes('## next steps') &&
      lower.includes('## critical context')) ||
    (hasCompactSys &&
      lower.includes('<conversation>') &&
      (lower.includes('summarize') || lower.includes('summary') || lower.includes('checkpoint')))
  ) {
    return true
  }
  if (
    lower.startsWith('first, reason in your scratchpad. then, generate the <state_snapshot>') ||
    (lower.includes('<state_snapshot>') && hasCompactSys)
  ) {
    return true
  }
  const isCcSummary = (s) =>
    s.startsWith('Your task is to create a detailed summary of the conversation so far,') ||
    s.startsWith('Your task is to create a detailed summary of the RECENT portion of the conversation —') ||
    s.startsWith(
      'Your task is to create a detailed summary of this conversation. This summary will be placed at the start of a continuing session;',
    )
  if (isCcSummary(text)) return hasCompactSys
  const ccPrefix =
    'CRITICAL: Respond with TEXT ONLY. Do NOT call any tools.\n\n' +
    '- Do NOT use Read, Bash, Grep, Glob, Edit, Write, or ANY other tool.\n' +
    '- You already have all the context you need in the conversation above.\n' +
    '- Tool calls will be REJECTED and will waste your only turn — you will fail the task.\n' +
    '- Your entire response must be plain text: '
  if (!text.startsWith(ccPrefix)) return false
  const rest = text.slice(ccPrefix.length)
  const sepIdx = rest.indexOf('.\n\n')
  if (sepIdx < 0) return false
  const fmt = rest.slice(0, sepIdx)
  if (fmt !== 'an <analysis> block followed by a <summary> block' && fmt !== 'a <summary> block') return false
  const tailMarker = '\n\nREMINDER: Do NOT call any tools. Respond with plain text only — '
  const markerIdx = rest.lastIndexOf(tailMarker)
  if (markerIdx < sepIdx + 3) return false
  const ask = rest.slice(sepIdx + 3, markerIdx)
  const trailer = rest.slice(markerIdx + tailMarker.length)
  if (!trailer.startsWith(`${fmt}. Tool calls will be rejected and you will fail the task.`)) return false
  return isCcSummary(ask) || ask.includes('<summary>')
}

function isCompactInboundPayload(body) {
  if (!isPlainObj(body)) return false
  const hasCompactSys = hasCompactSystemInPayload(body)
  const contentMatches = (content) => {
    if (typeof content === 'string') return matchesCompactLastUserPrompt(content, hasCompactSys)
    if (!Array.isArray(content)) return false
    return content.some(
      (b) =>
        isPlainObj(b) &&
        (b.type === 'text' || b.type === 'input_text') &&
        typeof b.text === 'string' &&
        matchesCompactLastUserPrompt(b.text, hasCompactSys),
    )
  }
  if (Array.isArray(body.messages)) {
    for (let i = body.messages.length - 1; i >= 0; i -= 1) {
      const m = body.messages[i]
      if (!isPlainObj(m) || m.role === 'system' || m.role === 'developer') continue
      return m.role === 'user' && contentMatches(m.content)
    }
    return false
  }
  if (Array.isArray(body.contents)) {
    for (let i = body.contents.length - 1; i >= 0; i -= 1) {
      const c = body.contents[i]
      if (!isPlainObj(c) || c.role === 'system' || c.role === 'developer') continue
      if (c.role != null && c.role !== 'user') return false
      return (
        Array.isArray(c.parts) &&
        c.parts.some(
          (p) =>
            isPlainObj(p) &&
            p.thought !== true &&
            typeof p.text === 'string' &&
            matchesCompactLastUserPrompt(p.text, hasCompactSys),
        )
      )
    }
    return false
  }
  if (typeof body.input === 'string') return matchesCompactLastUserPrompt(body.input, hasCompactSys)
  if (Array.isArray(body.input)) {
    for (let i = body.input.length - 1; i >= 0; i -= 1) {
      const item = body.input[i]
      if (!isPlainObj(item)) continue
      if (
        item.type === 'configuration_update' ||
        item.type === 'additional_tools' ||
        item.type === 'item_reference' ||
        item.role === 'system' ||
        item.role === 'developer'
      ) {
        continue
      }
      return item.role === 'user' && contentMatches(item.content)
    }
  }
  return false
}

function contentContainsAttachedBlock(content, textField = 'text', tagSpec) {
  if (typeof content === 'string') return isAttachedSystemEnvelopeText(content, tagSpec)
  if (!Array.isArray(content)) return false
  return content.some(
    (b) => isPlainObj(b) && typeof b[textField] === 'string' && isAttachedSystemEnvelopeText(b[textField], tagSpec),
  )
}

function hasAttachedSystemBlockInTurn1(protocol, body, tagSpec) {
  if (!isPlainObj(body)) return false
  if (protocol === 'anthropic' || protocol === 'openai-chat') {
    const msgs = Array.isArray(body.messages) ? body.messages : []
    for (const m of msgs) {
      if (!isPlainObj(m)) continue
      const r = typeof m.role === 'string' ? m.role.toLowerCase() : ''
      if (r === 'system' || r === 'developer' || r === 'tool' || r === 'function') continue
      if (r === 'assistant' || r === 'model') break
      if (r === 'user' && contentContainsAttachedBlock(m.content, 'text', tagSpec)) return true
    }
    return false
  }
  if (protocol === 'openai-responses') {
    if (typeof body.input === 'string') return isAttachedSystemEnvelopeText(body.input, tagSpec)
    const items = Array.isArray(body.input) ? body.input : []
    for (const it of items) {
      if (!isPlainObj(it)) continue
      const r = typeof it.role === 'string' ? it.role.toLowerCase() : ''
      if (r === 'system' || r === 'developer') continue
      if (
        r === 'assistant' ||
        r === 'model' ||
        it.type === 'reasoning' ||
        it.type === 'function_call' ||
        it.type === 'custom_tool_call' ||
        it.type === 'computer_call' ||
        it.type === 'local_shell_call'
      ) {
        break
      }
      if (it.type === 'input_text' && isAttachedSystemEnvelopeText(it.text, tagSpec)) return true
      if (r === 'user' && contentContainsAttachedBlock(it.content, 'text', tagSpec)) return true
    }
    return false
  }
  if (protocol === 'gemini') {
    const contents = Array.isArray(body.contents) ? body.contents : []
    for (const c of contents) {
      if (!isPlainObj(c)) continue
      const r = typeof c.role === 'string' ? c.role.toLowerCase() : ''
      if (r === 'system' || r === 'developer') continue
      if (r === 'model' || r === 'assistant') break
      if (!r || r === 'user') {
        if (contentContainsAttachedBlock(c.parts, 'text', tagSpec)) return true
      }
    }
  }
  return false
}

function collectTurn1UserTextPartsFromContent(content, out, tagSpec) {
  if (typeof content === 'string') {
    if (content && !isAttachedSystemEnvelopeText(content, tagSpec)) out.push(content)
    return
  }
  if (!Array.isArray(content)) return
  for (const blk of content) {
    if (!isPlainObj(blk)) continue
    if (blk.type === 'tool_result' || blk.type === 'image' || blk.type === 'image_url' || blk.type === 'document') {
      continue
    }
    if ((blk.type === 'text' || blk.type === 'input_text' || blk.type == null) && typeof blk.text === 'string') {
      if (blk.text && !isAttachedSystemEnvelopeText(blk.text, tagSpec)) out.push(blk.text)
    }
  }
}

function isRespCallType(t) {
  return (
    t === 'function_call' ||
    t === 'custom_tool_call' ||
    t === 'local_shell_call' ||
    t === 'shell_call' ||
    t === 'apply_patch_call' ||
    t === 'computer_call' ||
    t === 'tool_search_call'
  )
}

function isRespOutputType(t) {
  return (
    t === 'function_call_output' ||
    t === 'custom_tool_call_output' ||
    t === 'local_shell_call_output' ||
    t === 'shell_call_output' ||
    t === 'apply_patch_call_output' ||
    t === 'computer_call_output' ||
    t === 'tool_search_output'
  )
}

function extractTurn1UserTextForAttachmentBudget(protocol, body, tagSpec) {
  const parts = []
  if (protocol === 'anthropic' || protocol === 'openai-chat') {
    const msgs = Array.isArray(body.messages) ? body.messages : []
    for (const m of msgs) {
      if (!isPlainObj(m)) continue
      const r = typeof m.role === 'string' ? m.role.toLowerCase() : ''
      if (r === 'system' || r === 'developer' || r === 'tool' || r === 'function') continue
      if (r === 'assistant' || r === 'model') break
      if (r === 'user') collectTurn1UserTextPartsFromContent(m.content, parts, tagSpec)
    }
  } else if (protocol === 'openai-responses') {
    if (typeof body.input === 'string') {
      if (body.input && !isAttachedSystemEnvelopeText(body.input, tagSpec)) parts.push(body.input)
    } else if (Array.isArray(body.input)) {
      for (const it of body.input) {
        if (!isPlainObj(it)) continue
        const r = typeof it.role === 'string' ? it.role.toLowerCase() : ''
        if (r === 'system' || r === 'developer') continue
        if (r === 'assistant' || r === 'model' || it.type === 'reasoning' || isRespCallType(it.type)) {
          break
        }
        if (it.type === 'input_text' && typeof it.text === 'string') {
          if (it.text && !isAttachedSystemEnvelopeText(it.text, tagSpec)) parts.push(it.text)
        } else if (r === 'user') {
          collectTurn1UserTextPartsFromContent(it.content, parts, tagSpec)
        }
      }
    }
  } else if (protocol === 'gemini') {
    const contents = Array.isArray(body.contents) ? body.contents : []
    for (const c of contents) {
      if (!isPlainObj(c)) continue
      const r = typeof c.role === 'string' ? c.role.toLowerCase() : ''
      if (r === 'system' || r === 'developer') continue
      if (r === 'model' || r === 'assistant') break
      if (!r || r === 'user') {
        for (const p of Array.isArray(c.parts) ? c.parts : []) {
          if (!isPlainObj(p) || p.thought === true) continue
          if (p.functionResponse !== undefined || p.function_response !== undefined) continue
          if (
            p.inlineData !== undefined ||
            p.inline_data !== undefined ||
            p.fileData !== undefined ||
            p.file_data !== undefined
          ) {
            continue
          }
          if (typeof p.text === 'string' && p.text && !isAttachedSystemEnvelopeText(p.text, tagSpec)) parts.push(p.text)
        }
      }
    }
  }
  return parts.filter((s) => s.length > 0).join('\n')
}

function setProtocolTopLevelSystem(protocol, out, text) {
  const clean = typeof text === 'string' ? text.trim() : ''
  if (protocol === 'anthropic') {
    if (clean) out.system = clean
    else delete out.system
    return
  }
  if (protocol === 'openai-responses') {
    if (clean) out.instructions = clean
    else delete out.instructions
    return
  }
  if (protocol === 'gemini') {
    if (clean) out.systemInstruction = { parts: [{ text: clean }] }
    else delete out.systemInstruction
    return
  }
  if (protocol === 'openai-chat') {
    const msgs = Array.isArray(out.messages) ? [...out.messages] : []
    while (msgs.length > 0) {
      const r = typeof msgs[0]?.role === 'string' ? msgs[0].role.toLowerCase() : ''
      if (r !== 'system' && r !== 'developer') break
      msgs.shift()
    }
    if (clean) msgs.unshift({ role: 'system', content: clean })
    out.messages = msgs
  }
}

function extractTopLevelSystemForProtocol(protocol, body) {
  if (!isPlainObj(body)) return ''
  if (protocol === 'anthropic') {
    return typeof body.system === 'string' ? body.system : extractTextFromGenericContent(body.system)
  }
  if (protocol === 'openai-responses') {
    return typeof body.instructions === 'string' ? body.instructions : ''
  }
  if (protocol === 'gemini') {
    return extractSystemText(body.systemInstruction)
  }
  if (protocol === 'openai-chat') {
    const msgs = Array.isArray(body.messages) ? body.messages : []
    for (const m of msgs) {
      const r = typeof m?.role === 'string' ? m.role.toLowerCase() : ''
      if (r === 'system' || r === 'developer') return extractTextFromGenericContent(m.content)
      break
    }
  }
  return ''
}

function stripAttachedBlocksFromTurn1ContentArray(arr, tagSpec) {
  if (!Array.isArray(arr)) return arr
  const filtered = arr.filter(
    (b) =>
      !(
        isPlainObj(b) &&
        (b.type === 'text' || b.type === 'input_text' || b.type == null) &&
        isAttachedSystemEnvelopeText(b.text, tagSpec)
      ),
  )
  return filtered.length === arr.length ? arr : filtered
}

function stripAttachedBlocksFromTurn1(protocol, out, tagSpec) {
  if (protocol === 'anthropic' || protocol === 'openai-chat') {
    if (!Array.isArray(out.messages)) return
    out.messages = out.messages.map((m) => {
      if (!isPlainObj(m)) return m
      const r = typeof m.role === 'string' ? m.role.toLowerCase() : ''
      if (r !== 'user') return m
      if (typeof m.content === 'string' && isAttachedSystemEnvelopeText(m.content, tagSpec)) {
        return { ...m, content: [] }
      }
      if (Array.isArray(m.content)) {
        const nextC = stripAttachedBlocksFromTurn1ContentArray(m.content, tagSpec)
        if (nextC !== m.content) return { ...m, content: nextC }
      }
      return m
    })
    return
  }
  if (protocol === 'openai-responses') {
    if (typeof out.input === 'string' && isAttachedSystemEnvelopeText(out.input, tagSpec)) {
      out.input = []
      return
    }
    if (!Array.isArray(out.input)) return
    out.input = out.input
      .filter((it) => !(isPlainObj(it) && it.type === 'input_text' && isAttachedSystemEnvelopeText(it.text, tagSpec)))
      .map((it) => {
        if (!isPlainObj(it) || it.role !== 'user') return it
        if (typeof it.content === 'string' && isAttachedSystemEnvelopeText(it.content, tagSpec)) {
          return { ...it, content: [] }
        }
        if (Array.isArray(it.content)) {
          const nextC = stripAttachedBlocksFromTurn1ContentArray(it.content, tagSpec)
          if (nextC !== it.content) return { ...it, content: nextC }
        }
        return it
      })
    return
  }
  if (protocol === 'gemini' && Array.isArray(out.contents)) {
    out.contents = out.contents.map((c) => {
      if (!isPlainObj(c) || (c.role && c.role.toLowerCase() !== 'user') || !Array.isArray(c.parts)) return c
      const nextP = stripAttachedBlocksFromTurn1ContentArray(c.parts, tagSpec)
      return nextP !== c.parts ? { ...c, parts: nextP } : c
    })
  }
}

function insertAttachedIntoContentArray(contentArr, blockFactory, wrappedText, isLeadingAnchor, tagSpec) {
  const filtered = (Array.isArray(contentArr) ? contentArr : []).filter(
    (b) =>
      !(
        isPlainObj(b) &&
        typeof b.text === 'string' &&
        (!b.text.trim() || isAttachedSystemEnvelopeText(b.text, tagSpec))
      ),
  )
  let insertIdx = 0
  while (insertIdx < filtered.length && isLeadingAnchor(filtered[insertIdx])) {
    insertIdx += 1
  }
  filtered.splice(insertIdx, 0, blockFactory(wrappedText))
  return filtered
}

function insertAttachedPromptIntoTurn1(protocol, out, wrapped, tagSpec) {
  if (protocol === 'anthropic' || protocol === 'openai-chat') {
    const msgs = Array.isArray(out.messages) ? [...out.messages] : []
    let firstAssistantIdx = msgs.length
    let firstUserIdx = -1
    let insertSynthAt = 0
    for (let i = 0; i < msgs.length; i += 1) {
      const m = msgs[i]
      const r = typeof m?.role === 'string' ? m.role.toLowerCase() : ''
      if (r === 'assistant' || r === 'model') {
        firstAssistantIdx = i
        break
      }
      if (r === 'system' || r === 'developer' || r === 'tool' || r === 'function') {
        insertSynthAt = i + 1
        continue
      }
      if (r === 'user') {
        firstUserIdx = i
        break
      }
    }
    const blockFactory = (text) => ({ type: 'text', text })
    if (firstUserIdx >= 0 && firstUserIdx < firstAssistantIdx) {
      const targetMsg = msgs[firstUserIdx]
      if (typeof targetMsg.content === 'string') {
        const nextArr = isAttachedSystemEnvelopeText(targetMsg.content, tagSpec)
          ? [blockFactory(wrapped)]
          : [blockFactory(wrapped), ...(targetMsg.content ? [blockFactory(targetMsg.content)] : [])]
        msgs[firstUserIdx] = { ...targetMsg, content: nextArr }
      } else if (Array.isArray(targetMsg.content)) {
        msgs[firstUserIdx] = {
          ...targetMsg,
          content: insertAttachedIntoContentArray(
            targetMsg.content,
            blockFactory,
            wrapped,
            (b) => isPlainObj(b) && b.type === 'tool_result',
            tagSpec,
          ),
        }
      } else {
        msgs[firstUserIdx] = { ...targetMsg, content: [blockFactory(wrapped)] }
      }
    } else {
      msgs.splice(Math.min(insertSynthAt, firstAssistantIdx), 0, {
        role: 'user',
        content: [blockFactory(wrapped)],
      })
    }
    out.messages = msgs
    return
  }

  if (protocol === 'openai-responses') {
    const blockFactory = (text) => ({ type: 'input_text', text })
    if (out.input == null) {
      out.input = [{ type: 'message', role: 'user', content: [blockFactory(wrapped)] }]
      return
    }
    if (typeof out.input === 'string') {
      const arr = isAttachedSystemEnvelopeText(out.input, tagSpec)
        ? [blockFactory(wrapped)]
        : [blockFactory(wrapped), ...(out.input ? [blockFactory(out.input)] : [])]
      out.input = [{ type: 'message', role: 'user', content: arr }]
      return
    }
    if (Array.isArray(out.input)) {
      const items = [...out.input]
      let insertSynthAt = 0
      let firstUserIdx = -1
      let stopIdx = items.length
      for (let i = 0; i < items.length; i += 1) {
        const it = items[i]
        const r = typeof it?.role === 'string' ? it.role.toLowerCase() : ''
        if (r === 'system' || r === 'developer' || isRespOutputType(it?.type)) {
          insertSynthAt = i + 1
          continue
        }
        if (r === 'assistant' || r === 'model' || it?.type === 'reasoning' || isRespCallType(it?.type)) {
          stopIdx = i
          break
        }
        if (it?.type === 'input_text' || r === 'user') {
          firstUserIdx = i
          break
        }
      }
      if (firstUserIdx >= 0 && firstUserIdx < stopIdx) {
        const target = items[firstUserIdx]
        if (target?.type === 'input_text') {
          const arr = isAttachedSystemEnvelopeText(target.text, tagSpec)
            ? [blockFactory(wrapped)]
            : [blockFactory(wrapped), ...(target.text ? [blockFactory(target.text)] : [])]
          items[firstUserIdx] = { type: 'message', role: 'user', content: arr }
        } else if (typeof target.content === 'string') {
          const arr = isAttachedSystemEnvelopeText(target.content, tagSpec)
            ? [blockFactory(wrapped)]
            : [blockFactory(wrapped), ...(target.content ? [blockFactory(target.content)] : [])]
          items[firstUserIdx] = { ...target, content: arr }
        } else if (Array.isArray(target.content)) {
          items[firstUserIdx] = {
            ...target,
            content: insertAttachedIntoContentArray(
              target.content,
              blockFactory,
              wrapped,
              (b) => isPlainObj(b) && (b.type === 'tool_result' || isRespOutputType(b.type)),
              tagSpec,
            ),
          }
        } else {
          items[firstUserIdx] = { ...target, content: [blockFactory(wrapped)] }
        }
      } else {
        items.splice(Math.min(insertSynthAt, stopIdx), 0, {
          type: 'message',
          role: 'user',
          content: [blockFactory(wrapped)],
        })
      }
      out.input = items
    }
    return
  }

  if (protocol === 'gemini') {
    const contents = Array.isArray(out.contents) ? [...out.contents] : []
    let firstModelIdx = contents.length
    let firstUserIdx = -1
    let insertSynthAt = 0
    for (let i = 0; i < contents.length; i += 1) {
      const c = contents[i]
      const r = typeof c?.role === 'string' ? c.role.toLowerCase() : ''
      if (r === 'model' || r === 'assistant') {
        firstModelIdx = i
        break
      }
      if (r === 'system' || r === 'developer') {
        insertSynthAt = i + 1
        continue
      }
      if (!r || r === 'user') {
        firstUserIdx = i
        break
      }
    }
    const blockFactory = (text) => ({ text })
    if (firstUserIdx >= 0 && firstUserIdx < firstModelIdx) {
      const target = contents[firstUserIdx]
      contents[firstUserIdx] = {
        ...target,
        role: target.role || 'user',
        parts: insertAttachedIntoContentArray(
          target.parts,
          blockFactory,
          wrapped,
          (p) => isPlainObj(p) && (p.functionResponse !== undefined || p.function_response !== undefined),
          tagSpec,
        ),
      }
    } else {
      contents.splice(Math.min(insertSynthAt, firstModelIdx), 0, {
        role: 'user',
        parts: [blockFactory(wrapped)],
      })
    }
    out.contents = contents
  }
}

function applyPostWafSystemPlacement(
  protocol,
  out,
  {
    systemPlacementRequested = 'contents',
    inboundSystemMode = 'default',
    agyCliAutoStripped = false,
    hadInboundSystem = false,
    hasLeadingAttachedSystem = false,
    cleanedCallerSystem = '',
    cleanedGlobalPrompt = '',
    preserveTopLevelUntouched = false,
    effectiveIsCompact = false,
    maxAttachedPromptBytes = DEFAULT_ATTACHED_SYSTEM_PROMPT_LIMIT_BYTES,
    appliedRules,
    scopesTouched,
    tagSpec,
  } = {},
) {
  const systemPolicyMode = agyCliAutoStripped ? 'agy_cli_strip' : inboundSystemMode
  const callerTrimmed = typeof cleanedCallerSystem === 'string' ? cleanedCallerSystem.trim() : ''
  const globalTrimmed = typeof cleanedGlobalPrompt === 'string' ? cleanedGlobalPrompt.trim() : ''

  if (systemPolicyMode === 'strict_pure' || systemPolicyMode === 'agy_cli_strip') {
    if (hasLeadingAttachedSystem) stripAttachedBlocksFromTurn1(protocol, out, tagSpec)
    setProtocolTopLevelSystem(protocol, out, globalTrimmed)
    return {
      systemPolicyMode,
      systemPlacementEffective: hadInboundSystem ? 'stripped' : 'none',
    }
  }

  if (!callerTrimmed) {
    if (systemPlacementRequested === 'contents' && hasLeadingAttachedSystem) {
      setProtocolTopLevelSystem(protocol, out, globalTrimmed)
      appliedRules.add('inbound_system_placed_contents')
      return {
        systemPolicyMode,
        systemPlacementEffective: 'contents',
      }
    }
    if (!preserveTopLevelUntouched) {
      setProtocolTopLevelSystem(protocol, out, globalTrimmed)
    }
    const effectiveTop = preserveTopLevelUntouched
      ? extractTopLevelSystemForProtocol(protocol, out).trim()
      : globalTrimmed
    return {
      systemPolicyMode,
      systemPlacementEffective: effectiveTop ? 'system_prompt_append' : 'none',
    }
  }

  if (systemPlacementRequested !== 'contents') {
    if (!preserveTopLevelUntouched) {
      const merged = mergeGlobalAndCallerSystemText(callerTrimmed, globalTrimmed)
      setProtocolTopLevelSystem(protocol, out, merged)
    }
    const effectiveTop = extractTopLevelSystemForProtocol(protocol, out).trim()
    return {
      systemPolicyMode,
      systemPlacementEffective: effectiveTop ? 'system_prompt_append' : 'none',
    }
  }

  if (effectiveIsCompact) {
    const merged = mergeGlobalAndCallerSystemText(callerTrimmed, globalTrimmed)
    setProtocolTopLevelSystem(protocol, out, merged)
    appliedRules.add('inbound_system_compact_kept_append')
    scopesTouched.add('system')
    return {
      systemPolicyMode,
      systemPlacementEffective: 'system_prompt_append',
    }
  }

  const wrapped = wrapAttachedSystemPromptIdempotent(callerTrimmed, tagSpec)
  const turn1UserText = extractTurn1UserTextForAttachmentBudget(protocol, out, tagSpec)
  const totalBytes =
    Buffer.byteLength(wrapped, 'utf8') + (turn1UserText.length > 0 ? 1 : 0) + Buffer.byteLength(turn1UserText, 'utf8')

  if (totalBytes > maxAttachedPromptBytes) {
    const merged = mergeGlobalAndCallerSystemText(callerTrimmed, globalTrimmed)
    setProtocolTopLevelSystem(protocol, out, merged)
    appliedRules.add('inbound_system_contents_overflow_fallback_append')
    scopesTouched.add('system')
    return {
      systemPolicyMode,
      systemPlacementEffective: 'system_prompt_append',
    }
  }

  setProtocolTopLevelSystem(protocol, out, globalTrimmed)
  insertAttachedPromptIntoTurn1(protocol, out, wrapped, tagSpec)
  appliedRules.add('inbound_system_placed_contents')
  scopesTouched.add('system')
  scopesTouched.add('contents_envelope')
  return {
    systemPolicyMode,
    systemPlacementEffective: 'contents',
  }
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
  'custom_agent_profile',
])

// Zero-inject `agy acp --agent <name>`: the panel-configured
// `routing.compatibility.craggemini_custom_agent_profile`, falling back to `coding-agent`.
function resolveCustomAgentProfileForPolicy(policy) {
  return normalizeCragGeminiCustomAgentProfile(policy?.customAgentProfile ?? policy?.craggemini_custom_agent_profile)
}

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

function wrapMidTurnSystemReminder(
  rawText,
  {
    mode,
    appliedRules,
    scopesTouched = null,
    codemodeBudgetRef = null,
    wafConfig = DEFAULT_GEMINI_WAF_SANITIZER_CONFIG,
    customRules = [],
    dataUrlMode = undefined,
  },
) {
  if (typeof rawText !== 'string' || !rawText) return ''
  const waf = wafConfig || DEFAULT_GEMINI_WAF_SANITIZER_CONFIG
  let current = rawText
  if (waf.enabled !== false) {
    const folded = extractTextDataUrls(rawText, { mode: dataUrlMode, attachable: false })
    if (folded.changed) {
      appliedRules?.add('waf_text_data_url')
      scopesTouched?.add('data_urls')
      current = folded.text
    }
  }
  const cleaned = normalizeSystemText(current, {
    mode,
    deconflictHostTags: false,
    appliedRules,
    codemodeBudgetRef,
    wafConfig: waf,
    customRules,
    customLocation: 'user_message',
  }).trim()
  return cleaned
}

function buildWireImageBlock(protocol, media) {
  if (protocol === 'anthropic') {
    return {
      type: 'image',
      source: {
        type: 'base64',
        media_type: media.mimeType,
        data: media.data,
      },
    }
  }
  const dataUrl = `data:${media.mimeType};base64,${media.data}`
  if (protocol === 'openai-responses') {
    return {
      type: 'input_image',
      image_url: dataUrl,
    }
  }
  return {
    type: 'image_url',
    image_url: { url: dataUrl },
  }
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

/**
 * Copy-on-write recursive sanitizer for human-readable `description` strings inside JSON Schema
 * tool parameter nodes (CRAGGemini OAuth `target === 'antigravity'` only).
 * Never mutates tool names, property keys, `type`, `enum`, `required`, `const`, `default`, or `pattern`.
 */
function sanitizeToolSchemaPropertyDescriptions(schema, cleanFn, depth = 0) {
  if (depth > 32 || !isPlainObj(schema)) return schema
  let changed = false
  let out = schema

  if (typeof schema.description === 'string' && schema.description) {
    const nextDesc = cleanFn(schema.description)
    if (nextDesc !== schema.description) {
      out = { ...out, description: nextDesc }
      changed = true
    }
  }

  for (const mapKey of ['properties', 'patternProperties', '$defs', 'definitions']) {
    const mapVal = schema[mapKey]
    if (!isPlainObj(mapVal)) continue
    let mapChanged = false
    const nextMap = {}
    for (const [pk, pv] of Object.entries(mapVal)) {
      const nextSub = sanitizeToolSchemaPropertyDescriptions(pv, cleanFn, depth + 1)
      if (nextSub !== pv) mapChanged = true
      nextMap[pk] = nextSub
    }
    if (mapChanged) {
      if (!changed) {
        out = { ...out }
        changed = true
      }
      out[mapKey] = nextMap
    }
  }

  for (const singleKey of ['items', 'additionalProperties', 'contains', 'if', 'then', 'else']) {
    const val = schema[singleKey]
    if (Array.isArray(val)) {
      let arrChanged = false
      const nextArr = val.map((item) => {
        const nextItem = sanitizeToolSchemaPropertyDescriptions(item, cleanFn, depth + 1)
        if (nextItem !== item) arrChanged = true
        return nextItem
      })
      if (arrChanged) {
        if (!changed) {
          out = { ...out }
          changed = true
        }
        out[singleKey] = nextArr
      }
    } else if (isPlainObj(val)) {
      const nextSub = sanitizeToolSchemaPropertyDescriptions(val, cleanFn, depth + 1)
      if (nextSub !== val) {
        if (!changed) {
          out = { ...out }
          changed = true
        }
        out[singleKey] = nextSub
      }
    }
  }

  for (const listKey of ['anyOf', 'oneOf', 'allOf', 'prefixItems']) {
    const val = schema[listKey]
    if (!Array.isArray(val)) continue
    let arrChanged = false
    const nextArr = val.map((item) => {
      const nextItem = sanitizeToolSchemaPropertyDescriptions(item, cleanFn, depth + 1)
      if (nextItem !== item) arrChanged = true
      return nextItem
    })
    if (arrChanged) {
      if (!changed) {
        out = { ...out }
        changed = true
      }
      out[listKey] = nextArr
    }
  }

  return changed ? out : schema
}

function resolveWireLeadingInjectionBoundary(
  protocol,
  turns,
  { isRespCallType = null, extraDecodableTextMimes = null, foldedReminderBlocks = null } = {},
) {
  if (!Array.isArray(turns) || turns.length === 0) {
    return { firstModelIdx: 0, boundary: { turnIdx: 0, partIdx: null } }
  }
  let firstModelIdx = turns.length
  for (let i = 0; i < turns.length; i += 1) {
    const t = turns[i]
    if (!isPlainObj(t)) continue
    const role = typeof t.role === 'string' ? t.role.toLowerCase() : ''
    if (role === 'assistant') {
      firstModelIdx = i
      break
    }
    if (protocol === 'openai-responses' && (t.type === 'reasoning' || (isRespCallType && isRespCallType(t.type)))) {
      firstModelIdx = i
      break
    }
  }

  let fallbackUserTurn = null
  for (let ti = firstModelIdx - 1; ti >= 0; ti -= 1) {
    const t = turns[ti]
    if (!isPlainObj(t)) continue
    if (protocol === 'openai-responses') {
      if (t.type === 'input_text' && typeof t.text === 'string') {
        if (fallbackUserTurn === null) fallbackUserTurn = ti
        if (!isBillingMetadata(t.text)) return { firstModelIdx, boundary: { turnIdx: ti, partIdx: 0 } }
        continue
      }
      if (t.type === 'input_file') {
        const dec = decodeInlineTextDataUri(t.file_data || t.file_url, t.media_type || t.mime_type, t.filename, {
          extraDecodableTextMimes,
        })
        if (dec !== null) {
          if (fallbackUserTurn === null) fallbackUserTurn = ti
          if (!isBillingMetadata(dec)) return { firstModelIdx, boundary: { turnIdx: ti, partIdx: 0 } }
        }
        continue
      }
    }
    const role = typeof t.role === 'string' ? t.role.toLowerCase() : ''
    const isUser =
      protocol === 'anthropic'
        ? t.role === 'user'
        : protocol === 'openai-chat'
          ? role === 'user'
          : role === 'user' || (!role && !t.type && (typeof t.content === 'string' || Array.isArray(t.content)))
    if (!isUser) continue
    if (fallbackUserTurn === null) fallbackUserTurn = ti
    if (typeof t.content === 'string') {
      if (!isBillingMetadata(t.content)) return { firstModelIdx, boundary: { turnIdx: ti, partIdx: 0 } }
      continue
    }
    if (Array.isArray(t.content)) {
      for (let pi = t.content.length - 1; pi >= 0; pi -= 1) {
        const part = t.content[pi]
        if (foldedReminderBlocks?.has(part)) continue
        if (typeof part === 'string') {
          if (!isBillingMetadata(part)) return { firstModelIdx, boundary: { turnIdx: ti, partIdx: pi } }
          continue
        }
        if (!isPlainObj(part)) continue
        if (protocol === 'anthropic') {
          if (part.type === 'text' && typeof part.text === 'string') {
            if (!isBillingMetadata(part.text)) return { firstModelIdx, boundary: { turnIdx: ti, partIdx: pi } }
            continue
          }
          if (part.type === 'document' && isPlainObj(part.source)) {
            if (part.source.type === 'content' && Array.isArray(part.source.content)) {
              return { firstModelIdx, boundary: { turnIdx: ti, partIdx: pi } }
            }
            if (
              part.source.type === 'text' ||
              (part.source.type === 'base64' &&
                isInlinePlainTextMime(part.source.media_type, { extraDecodableTextMimes })) ||
              (part.source.type === 'url' &&
                typeof part.source.url === 'string' &&
                part.source.url.trim().startsWith('data:'))
            ) {
              return { firstModelIdx, boundary: { turnIdx: ti, partIdx: pi } }
            }
          }
        } else {
          if (typeof part.text === 'string') {
            if (!isBillingMetadata(part.text)) return { firstModelIdx, boundary: { turnIdx: ti, partIdx: pi } }
            continue
          }
          if (protocol === 'openai-chat' && part.type === 'file' && isPlainObj(part.file)) {
            const dec = decodeInlineTextDataUri(
              part.file.file_data || part.file.data,
              part.file.media_type || part.file.mime_type,
              part.file.filename,
              { extraDecodableTextMimes },
            )
            if (dec !== null) return { firstModelIdx, boundary: { turnIdx: ti, partIdx: pi } }
          } else if (protocol === 'openai-responses' && part.type === 'input_file') {
            const dec = decodeInlineTextDataUri(
              part.file_data || part.file_url,
              part.media_type || part.mime_type,
              part.filename,
              { extraDecodableTextMimes },
            )
            if (dec !== null) return { firstModelIdx, boundary: { turnIdx: ti, partIdx: pi } }
          }
        }
      }
    }
  }
  return { firstModelIdx, boundary: { turnIdx: fallbackUserTurn ?? 0, partIdx: null } }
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
    codemodeBudgetRef = null,
    skipContentsSystemWaf = false,
    isLeadingSystemScope = false,
    isPrecedingUserTurn = false,
    isAnchoredScope = true,
    wafConfig = DEFAULT_GEMINI_WAF_SANITIZER_CONFIG,
    customRules = [],
    tagSpec,
  },
) {
  if (typeof text !== 'string' || !text) return text
  const spec = resolveSystemPromptTagSpec(tagSpec)
  if (isAttachedSystemEnvelopeText(text, spec)) {
    const attachedRes = cleanStandaloneAttachedSystemEnvelope(text, {
      mode,
      preset,
      appliedRules,
      codemodeBudgetRef,
      wafConfig,
      customRules,
      tagSpec: spec,
    })
    if (attachedRes.touchedEnvelope) scopesTouched.add('contents_envelope')
    if (attachedRes.wafHit) scopesTouched.add('contents_waf')
    return attachedRes.text
  }
  let current = stripIllegalControlChars(text)
  if (current !== text) appliedRules.add('transport_control_chars')
  const waf = wafConfig || DEFAULT_GEMINI_WAF_SANITIZER_CONFIG
  const wafEnabled = waf.enabled !== false
  const stripCtfPolicy = wafEnabled
    ? resolveEffectiveWafCtfPolicy(waf.strip_ctf_policy, { target: 'antigravity', mode })
    : false
  const runLeadingSystem = mode !== 'off' && isLeadingSystemScope && !skipContentsSystemWaf

  if (runLeadingSystem && !(isPrecedingUserTurn && hasSystemEnvelopeTag(current))) {
    const idNext = normalizeClientIdentityForCrag(current, appliedRules)
    if (idNext !== current) {
      scopesTouched.add('contents_envelope')
      current = idNext
    }
  }

  let headerChanged = false
  if (wafEnabled) {
    const headerRes = cleanWafHeaderText(current, {
      codemodeBudgetRef,
      stripBillingHeaders: waf.strip_billing_headers !== false,
      stripSdkIntroLines: mode !== 'off',
      stripCtfPolicy,
      rewriteAgentGuidelines: mode !== 'off' && waf.rewrite_agent_guidelines !== false,
      rewriteCodemode: mode !== 'off' && waf.rewrite_codemode !== false,
    })
    headerChanged = headerRes.changed
    if (headerChanged) {
      mergeRuleIds(appliedRules, headerRes.rulesApplied)
      if (mode === 'off') scopesTouched.add('contents_hygiene')
      else scopesTouched.add('contents_waf')
      current = headerRes.text
    }
    if (Array.isArray(customRules) && customRules.length > 0 && current) {
      const customRes = applyWafCustomRulesToText(current, customRules, {
        protectFencedCode: true,
        location: 'user_message',
        rulesApplied: appliedRules,
      })
      if (customRes.changed) {
        headerChanged = true
        if (mode === 'off') scopesTouched.add('contents_hygiene')
        else scopesTouched.add('contents_waf')
        current = customRes.text
      }
    }
  }
  let norm = current
  if (mode !== 'off') {
    const runAnchoredRegions = (input) => {
      const anchoredRules = new Set()
      const anchoredRes = normalizeAnchoredRegions(input, {
        stripPipelineMarkers:
          !wafEnabled || skipContentsSystemWaf
            ? null
            : (inner) =>
                stripPipelineMarkers(inner, {
                  selfIdentityBlocks: [],
                  stripCtfPolicy,
                  stripBillingHeaders: waf.strip_billing_headers !== false,
                }),
        normalizeSemanticDirectives:
          !wafEnabled || waf.rewrite_agent_guidelines === false || skipContentsSystemWaf
            ? null
            : (inner) => normalizeSemanticDirectives(inner),
        normalizeSystemIdentity: skipContentsSystemWaf
          ? null
          : (inner) =>
              applyCragSystemIdentityAndRules(inner, {
                mode,
                preset,
                deconflictHostTags: false,
                appliedRules: anchoredRules,
                wafEnabled,
                rewriteAgentGuidelines: wafEnabled && waf.rewrite_agent_guidelines !== false,
                unwrapSystemReminder: false,
              }),
      })
      if (anchoredRes.changed) {
        mergeRuleIds(appliedRules, anchoredRes.rulesApplied)
        mergeRuleIds(appliedRules, anchoredRules)
        if (hasWafRuleId(anchoredRes.rulesApplied) || hasWafRuleId(anchoredRules)) {
          scopesTouched.add('contents_waf')
        }
        scopesTouched.add('contents_envelope')
        return anchoredRes.text
      }
      return input
    }

    if (runLeadingSystem) {
      if (wafEnabled) {
        const markerRes = stripPipelineMarkers(norm, {
          selfIdentityBlocks: [],
          stripCtfPolicy,
          stripBillingHeaders: waf.strip_billing_headers !== false,
        })
        if (markerRes.changed) {
          mergeRuleIds(appliedRules, markerRes.rulesApplied)
          scopesTouched.add('contents_waf')
          norm = markerRes.text
        }
      }
      if (isPrecedingUserTurn && hasSystemEnvelopeTag(norm)) {
        norm = runAnchoredRegions(norm)
        norm = normalizeContentPartText(norm, {
          isFirstUserNoSystem: false,
          mode,
          preset,
          appliedRules,
          scopesTouched,
          escapeSlashes: false,
          wafConfig: waf,
          skipContentsSystemWaf,
          isPrecedingUserTurn: true,
          tagSpec: spec,
        })
      } else {
        const localRules = new Set()
        const sysNext = applyCragSystemIdentityAndRules(norm, {
          mode,
          preset,
          deconflictHostTags: false,
          appliedRules: localRules,
          wafEnabled,
          rewriteAgentGuidelines: wafEnabled && waf.rewrite_agent_guidelines !== false,
          unwrapSystemReminder: true,
        })
        if (localRules.size > 0) {
          mergeRuleIds(appliedRules, localRules)
          if (hasWafRuleId(localRules)) scopesTouched.add('contents_waf')
        }
        if (sysNext !== norm) {
          scopesTouched.add('contents_envelope')
          norm = sysNext
        }
      }
    } else {
      if (isAnchoredScope) {
        norm = runAnchoredRegions(norm)
      }
      norm = normalizeContentPartText(norm, {
        isFirstUserNoSystem,
        mode,
        preset,
        appliedRules,
        scopesTouched,
        escapeSlashes: false,
        wafConfig: waf,
        skipContentsSystemWaf,
        isPrecedingUserTurn,
        tagSpec: spec,
      })
    }
    if (preset === 'official_full') {
      const deconflicted = deconflictHostReservedTags(norm, appliedRules)
      if (deconflicted !== norm) {
        scopesTouched.add('contents_envelope')
        norm = deconflicted
      }
    }
  }
  const sanitized = sanitizeAcpUserText(norm, { escapeSlashes })
  if (!sanitized.trim() && (headerChanged || norm !== current)) return '.'
  return sanitized
}

function cleanTurnModelString(
  text,
  {
    mode,
    appliedRules,
    scopesTouched,
    codemodeBudgetRef = null,
    wafConfig = DEFAULT_GEMINI_WAF_SANITIZER_CONFIG,
    customRules = [],
  },
) {
  if (typeof text !== 'string' || !text) return text
  let current = stripIllegalControlChars(text)
  if (current !== text) appliedRules.add('transport_control_chars')
  const waf = wafConfig || DEFAULT_GEMINI_WAF_SANITIZER_CONFIG
  const wafEnabled = waf.enabled !== false
  if (wafEnabled && mode !== 'off') {
    const stripCtfPolicy = resolveEffectiveWafCtfPolicy(waf.strip_ctf_policy, { target: 'antigravity', mode })
    const headerRes = cleanWafHeaderText(current, {
      codemodeBudgetRef,
      preserveLayout: true,
      stripBillingHeaders: waf.strip_billing_headers !== false,
      stripSdkIntroLines: true,
      stripCtfPolicy,
      rewriteAgentGuidelines: waf.rewrite_agent_guidelines !== false,
      rewriteCodemode: waf.rewrite_codemode !== false,
    })
    if (headerRes.changed) {
      mergeRuleIds(appliedRules, headerRes.rulesApplied)
      scopesTouched.add('contents_waf')
      current = headerRes.text
    }
  }
  if (wafEnabled && Array.isArray(customRules) && customRules.length > 0 && current) {
    const customRes = applyWafCustomRulesToText(current, customRules, {
      protectFencedCode: true,
      location: 'user_message',
      rulesApplied: appliedRules,
    })
    if (customRes.changed) {
      scopesTouched.add(mode === 'off' ? 'contents_hygiene' : 'contents_waf')
      current = customRes.text
    }
  }
  return current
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
  {
    protocol,
    mode,
    appliedRules,
    scopesTouched,
    strippedFields,
    wafConfig = DEFAULT_GEMINI_WAF_SANITIZER_CONFIG,
    toolCustomRules = [],
  },
) {
  const toolSchemasByName = new Map()
  const schemaKey = (name, namespace) =>
    protocol === 'openai-responses' ? responsesToolIdentity(name, namespace) : name
  let out = body
  const toolsCodemodeBudgetRef = { remaining: PI_CODEMODE_SCAN_MAX_CHARS }
  const waf = wafConfig || DEFAULT_GEMINI_WAF_SANITIZER_CONFIG
  const allowToolWaf = waf.enabled !== false && waf.sanitize_tools_description !== false
  const cleanDescription = (desc) => {
    if (typeof desc !== 'string' || !desc) return desc
    if (!allowToolWaf) {
      const cleanCtrl = stripIllegalControlChars(desc)
      if (cleanCtrl !== desc) {
        appliedRules.add('transport_control_chars')
        scopesTouched.add('tools')
      }
      return cleanCtrl
    }
    let next =
      mode === 'off'
        ? stripIllegalControlChars(desc)
        : normalizeSystemText(desc, {
            mode,
            deconflictHostTags: false,
            appliedRules,
            codemodeBudgetRef: toolsCodemodeBudgetRef,
            wafConfig: waf,
            customRules: toolCustomRules,
            customLocation: 'tools',
          })
    if (mode === 'off' && toolCustomRules.length > 0 && next) {
      const customRes = applyWafCustomRulesToText(next, toolCustomRules, {
        protectFencedCode: true,
        location: 'tools',
        rulesApplied: appliedRules,
      })
      if (customRes.changed) next = customRes.text
    }
    if (next !== desc) {
      if (mode === 'off' && next === stripIllegalControlChars(desc)) appliedRules.add('transport_control_chars')
      scopesTouched.add('tools')
    }
    return next
  }
  const cleanSchemaDescription = (desc) => {
    if (typeof desc !== 'string' || !desc) return desc
    if (!allowToolWaf || mode === 'off') return desc
    const next = normalizeSystemText(desc, {
      mode,
      deconflictHostTags: false,
      appliedRules,
      codemodeBudgetRef: toolsCodemodeBudgetRef,
      wafConfig: waf,
      customRules: [],
      customLocation: 'tools',
    })
    if (next !== desc) scopesTouched.add('tools')
    return next
  }
  const cleanRootToolSchema = (rawSchema) => {
    const cleaned = sanitizeWireToolSchema(rawSchema, { isRoot: true })
    const noCollision = avoidAgyBridgeParamCollisions(cleaned, { clientSchema: rawSchema })
    return allowToolWaf && mode !== 'off'
      ? sanitizeToolSchemaPropertyDescriptions(noCollision, cleanSchemaDescription)
      : noCollision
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

  const autoFallbackEffort = () => {
    if (th.default_effort && th.default_effort !== 'off') return th.default_effort
    if (th.supported_efforts.length > 0) return clampEffortToSupported('auto', th.supported_efforts)
    return 'medium'
  }

  const clampSupportedEffort = (rawVal) => {
    if (typeof rawVal !== 'string' || !rawVal.trim()) return autoFallbackEffort()
    if (isDisableEffortString(rawVal)) return '__DISABLE__'
    const trimmedLower = rawVal.trim().toLowerCase()
    if (trimmedLower === 'auto' || trimmedLower === 'adaptive') {
      return autoFallbackEffort()
    }
    if (trimmedLower === 'max' && th.supported_efforts.includes('max')) return 'max'
    const normalized = normalizeGeminiEffortToken(trimmedLower)
    if (!normalized) return autoFallbackEffort()
    if (th.supported_efforts.length > 0) {
      return clampEffortToSupported(normalized, th.supported_efforts)
    }
    return normalized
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
  if (out.reasoning_effort !== undefined && out.reasoning_effort !== null) {
    if (typeof out.reasoning_effort !== 'string' || !isDisableEffortString(out.reasoning_effort)) {
      const clamped = clampSupportedEffort(out.reasoning_effort)
      if (clamped && clamped !== '__DISABLE__' && clamped !== out.reasoning_effort) {
        touch()
        out.reasoning_effort = clamped
      }
    }
  }
  if (isPlainObj(out.reasoning) && out.reasoning.effort !== undefined && out.reasoning.effort !== null) {
    if (typeof out.reasoning.effort !== 'string' || !isDisableEffortString(out.reasoning.effort)) {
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

  // 5. Normalize Gemini `generationConfig` snake_case keys & `thinkingConfig` (`level` vs `budget`)
  if (out.generation_config !== undefined) {
    touch()
    if (out.generationConfig === undefined) out.generationConfig = out.generation_config
    delete out.generation_config
  }
  if (isPlainObj(out.generationConfig)) {
    const GEN_CFG_SNAKE_TO_CAMEL = {
      max_output_tokens: 'maxOutputTokens',
      top_p: 'topP',
      top_k: 'topK',
      stop_sequences: 'stopSequences',
      response_mime_type: 'responseMimeType',
      response_schema: 'responseSchema',
      response_json_schema: 'responseJsonSchema',
      response_modalities: 'responseModalities',
      candidate_count: 'candidateCount',
      frequency_penalty: 'frequencyPenalty',
      presence_penalty: 'presencePenalty',
      media_resolution: 'mediaResolution',
      response_logprobs: 'responseLogprobs',
      speech_config: 'speechConfig',
      image_config: 'imageConfig',
      enable_enhanced_civic_answers: 'enableEnhancedCivicAnswers',
      routing_config: 'routingConfig',
    }
    let rawGc = out.generationConfig
    let gcSnakeChanged = false
    const normGc = {}
    for (const [k, v] of Object.entries(rawGc)) {
      const mapped = GEN_CFG_SNAKE_TO_CAMEL[k]
      if (mapped) {
        gcSnakeChanged = true
        if (!(mapped in rawGc)) {
          normGc[mapped] = v
        }
      } else {
        normGc[k] = v
      }
    }
    if (isPlainObj(normGc.imageConfig)) {
      const ic = normGc.imageConfig
      if ('aspect_ratio' in ic || 'image_size' in ic) {
        gcSnakeChanged = true
        const nextIc = { ...ic }
        if ('aspect_ratio' in nextIc) {
          if (!('aspectRatio' in nextIc)) nextIc.aspectRatio = nextIc.aspect_ratio
          delete nextIc.aspect_ratio
        }
        if ('image_size' in nextIc) {
          if (!('imageSize' in nextIc)) nextIc.imageSize = nextIc.image_size
          delete nextIc.image_size
        }
        normGc.imageConfig = nextIc
      }
    }
    if (gcSnakeChanged) {
      touch()
      out.generationConfig = normGc
      rawGc = normGc
    }
    const rawTc = rawGc.thinkingConfig !== undefined ? rawGc.thinkingConfig : rawGc.thinking_config
    const buildAutoTc = () => {
      const autoEff = autoFallbackEffort()
      if (th.mode === 'level') {
        const allowed = th.allowed_levels.length ? th.allowed_levels : th.supported_efforts
        const lvl = allowed.length ? clampEffortToSupported(autoEff, allowed) : autoEff || 'medium'
        return { includeThoughts: true, thinkingLevel: lvl || 'medium' }
      }
      if (th.supports_budget) {
        return {
          includeThoughts: true,
          thinkingBudget: thinkingBudgetFromEffort(autoEff || 'medium', {
            minBudget: th.budget_range?.min ?? 0,
            maxBudget: th.budget_range?.max ?? 24576,
          }),
        }
      }
      return null
    }
    if (rawTc !== undefined && !isPlainObj(rawTc)) {
      const autoTc = buildAutoTc()
      touch()
      const nextGc = { ...rawGc }
      delete nextGc.thinking_config
      if (autoTc) nextGc.thinkingConfig = autoTc
      else delete nextGc.thinkingConfig
      if (Object.keys(nextGc).length) out.generationConfig = nextGc
      else delete out.generationConfig
    } else if (isPlainObj(rawTc)) {
      let tcChanged = rawGc.thinking_config !== undefined
      const nextTc = {}
      const rawInc = rawTc.includeThoughts ?? rawTc.include_thoughts
      const rawLvl = rawTc.thinkingLevel !== undefined ? rawTc.thinkingLevel : rawTc.thinking_level
      const rawBgt = rawTc.thinkingBudget !== undefined ? rawTc.thinkingBudget : rawTc.thinking_budget
      const hasRawLvl = rawLvl !== undefined && rawLvl !== null
      const hasRawBgt = rawBgt !== undefined && rawBgt !== null
      const numBgt = hasRawBgt && Number.isFinite(Number(rawBgt)) ? Math.round(Number(rawBgt)) : null
      if (
        rawTc.include_thoughts !== undefined ||
        rawTc.thinking_level !== undefined ||
        rawTc.thinking_budget !== undefined
      ) {
        tcChanged = true
      }

      const lvlDisabled = hasRawLvl && typeof rawLvl === 'string' && isDisableEffortString(rawLvl)
      const bgtDisabled = numBgt === 0

      if (th.mode === 'level') {
        if (lvlDisabled || bgtDisabled) {
          nextTc.thinkingLevel = 'low'
          nextTc.includeThoughts = false
          if (rawTc.thinkingLevel !== 'low' || rawTc.includeThoughts !== false || rawBgt !== undefined) tcChanged = true
        } else {
          if (typeof rawInc === 'boolean') nextTc.includeThoughts = rawInc
          const allowed = th.allowed_levels.length ? th.allowed_levels : th.supported_efforts
          const autoEff = autoFallbackEffort()
          const autoLvl = allowed.length ? clampEffortToSupported(autoEff, allowed) : autoEff || 'medium'
          if (hasRawLvl) {
            const normLvl = typeof rawLvl === 'string' ? normalizeGeminiEffortToken(rawLvl) : ''
            const clamped = normLvl ? (allowed.length ? clampEffortToSupported(normLvl, allowed) : normLvl) : autoLvl
            nextTc.thinkingLevel = clamped
            if (clamped !== rawLvl) tcChanged = true
          } else if (numBgt != null && numBgt > 0) {
            const mapped = effortFromThinkingBudget(numBgt)
            nextTc.thinkingLevel = allowed.length ? clampEffortToSupported(mapped, allowed) : mapped || autoLvl
            tcChanged = true
          } else if (hasRawBgt || typeof rawInc !== 'boolean') {
            nextTc.thinkingLevel = autoLvl
            if (typeof rawInc !== 'boolean') nextTc.includeThoughts = true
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
          const autoBudget = thinkingBudgetFromEffort(autoFallbackEffort() || 'medium', {
            minBudget: th.budget_range?.min ?? 0,
            maxBudget: th.budget_range?.max ?? 24576,
          })
          if (numBgt != null && numBgt > 0) {
            const maxB = th.budget_range?.max ?? 24576
            const clampedB = Math.min(maxB, Math.max(1, numBgt))
            nextTc.thinkingBudget = clampedB
            if (clampedB !== rawBgt) tcChanged = true
          } else if (hasRawLvl) {
            const normLvl = typeof rawLvl === 'string' ? normalizeGeminiEffortToken(rawLvl) : ''
            nextTc.thinkingBudget = normLvl
              ? thinkingBudgetFromEffort(normLvl, {
                  minBudget: th.budget_range?.min ?? 0,
                  maxBudget: th.budget_range?.max ?? 24576,
                })
              : autoBudget
            tcChanged = true
          } else if (hasRawBgt || typeof rawInc !== 'boolean') {
            nextTc.thinkingBudget = autoBudget
            if (typeof rawInc !== 'boolean') nextTc.includeThoughts = true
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

function hasAnthropicInlineToolDirectives(messages) {
  if (!Array.isArray(messages)) return false
  for (let i = 0; i < messages.length; i += 1) {
    const m = messages[i]
    if (!isPlainObj(m) || !Array.isArray(m.content)) continue
    for (let j = 0; j < m.content.length; j += 1) {
      const t = m.content[j]?.type
      if (t === 'tool_addition' || t === 'tool_removal') return true
    }
  }
  return false
}

function peekWireStaticSystemInfo(protocol, body) {
  if (!isPlainObj(body)) return { staticRaw: '', leadIdx: 0, topSys: '', rawInstructionsTrim: '' }
  if (protocol === 'anthropic') {
    const staticParts = []
    if (typeof body.system === 'string' && body.system.trim()) {
      staticParts.push(body.system)
    } else if (Array.isArray(body.system)) {
      for (const blk of body.system) {
        if (typeof blk === 'string' && blk.trim()) staticParts.push(blk)
        else if (isPlainObj(blk) && typeof blk.text === 'string' && blk.text.trim()) staticParts.push(blk.text)
      }
    }
    const msgs = Array.isArray(body.messages) ? body.messages : []
    let leadIdx = 0
    let sawLeadingDirective = false
    while (leadIdx < msgs.length) {
      const m = msgs[leadIdx]
      const r = typeof m?.role === 'string' ? m.role.toLowerCase() : ''
      if (r !== 'system' && r !== 'developer') break
      let hasDirBlock = false
      const texts = []
      if (Array.isArray(m?.content)) {
        for (const blk of m.content) {
          if (isPlainObj(blk) && ['tool_addition', 'tool_removal', 'tool_reference', 'clear_at'].includes(blk.type)) {
            hasDirBlock = true
            continue
          }
          if (isPlainObj(blk) && typeof blk.text === 'string' && blk.text.trim()) texts.push(blk.text)
          else if (typeof blk === 'string' && blk.trim()) texts.push(blk)
        }
      } else if (typeof m?.content === 'string' && m.content.trim()) {
        texts.push(m.content)
      }
      const hasDirective = hasDirBlock || isPlainObj(m?.output_config)
      if (!hasDirective && leadIdx + 1 >= msgs.length && leadIdx === 0 && !sawLeadingDirective) break
      for (const t of texts) staticParts.push(t)
      if (hasDirective) sawLeadingDirective = true
      leadIdx += 1
    }
    return { staticRaw: staticParts.join('\n\n'), leadIdx, topSys: '', rawInstructionsTrim: '' }
  }
  if (protocol === 'openai-chat') {
    const msgs = Array.isArray(body.messages) ? body.messages : []
    const staticParts = []
    let leadIdx = 0
    while (leadIdx < msgs.length) {
      const m = msgs[leadIdx]
      const r = typeof m?.role === 'string' ? m.role.toLowerCase() : ''
      if (r !== 'system' && r !== 'developer') break
      if (leadIdx + 1 >= msgs.length && leadIdx === 0) break
      const txt = extractTextFromGenericContent(m.content)
      if (txt.trim()) staticParts.push(txt)
      leadIdx += 1
    }
    return { staticRaw: staticParts.join('\n\n'), leadIdx, topSys: '', rawInstructionsTrim: '' }
  }
  if (protocol === 'openai-responses') {
    const staticParts = []
    if (typeof body.instructions === 'string' && body.instructions.trim()) {
      staticParts.push(body.instructions)
    }
    let leadIdx = 0
    if (Array.isArray(body.input)) {
      const items = body.input
      while (leadIdx < items.length) {
        const it = items[leadIdx]
        const r = typeof it?.role === 'string' ? it.role.toLowerCase() : ''
        if (r !== 'system' && r !== 'developer') break
        if (leadIdx + 1 >= items.length && leadIdx === 0) break
        const txt = extractTextFromGenericContent(it.content)
        if (txt.trim()) staticParts.push(txt)
        leadIdx += 1
      }
    }
    return {
      staticRaw: staticParts.join('\n\n'),
      leadIdx,
      topSys: '',
      rawInstructionsTrim: typeof body.instructions === 'string' ? body.instructions.trim() : '',
    }
  }
  if (protocol === 'gemini') {
    const topSys = extractSystemText(body.systemInstruction ?? body.system_instruction)
    const staticParts = topSys ? [topSys] : []
    const rawContents = Array.isArray(body.contents) ? body.contents : []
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
    return { staticRaw: staticParts.join('\n\n'), leadIdx, topSys, rawInstructionsTrim: '' }
  }
  return { staticRaw: '', leadIdx: 0, topSys: '', rawInstructionsTrim: '' }
}

function collectWireToolSchemasOnly(protocol, body) {
  const toolSchemasByName = new Map()
  if (!isPlainObj(body)) return toolSchemasByName
  const schemaKey = (name, namespace) =>
    protocol === 'openai-responses' ? responsesToolIdentity(name, namespace) : name
  if (Array.isArray(body.tools)) {
    for (const entry of body.tools) {
      if (!isPlainObj(entry)) continue
      if (protocol === 'anthropic') {
        const typeLower = typeof entry.type === 'string' ? entry.type.trim().toLowerCase() : ''
        if (typeLower.startsWith('advisor')) continue
      }
      const rawFuncDecls = Array.isArray(entry.functionDeclarations)
        ? entry.functionDeclarations
        : Array.isArray(entry.function_declarations)
          ? entry.function_declarations
          : null
      if (rawFuncDecls) {
        for (const decl of rawFuncDecls) {
          if (!isPlainObj(decl)) continue
          const name = typeof decl.name === 'string' ? decl.name : ''
          const rawSchema = isPlainObj(decl.parameters)
            ? decl.parameters
            : isPlainObj(decl.parametersJsonSchema)
              ? decl.parametersJsonSchema
              : isPlainObj(decl.parameters_json_schema)
                ? decl.parameters_json_schema
                : null
          if (name && rawSchema) toolSchemasByName.set(schemaKey(name), rawSchema)
        }
        continue
      }
      if (entry.type === 'namespace' && Array.isArray(entry.tools)) {
        for (const child of entry.tools) {
          if (!isPlainObj(child)) continue
          const childFn = child.type === 'function' && isPlainObj(child.function) ? child.function : null
          if (childFn) {
            const cName = typeof childFn.name === 'string' ? childFn.name : ''
            if (cName && isPlainObj(childFn.parameters)) {
              toolSchemasByName.set(schemaKey(cName, entry.name), childFn.parameters)
            }
          } else {
            const cName = typeof child.name === 'string' ? child.name : ''
            if (cName && isPlainObj(child.parameters)) {
              toolSchemasByName.set(schemaKey(cName, entry.name), child.parameters)
            }
          }
        }
        continue
      }
      if (entry.type === 'function' && isPlainObj(entry.function)) {
        const fn = entry.function
        const name = typeof fn.name === 'string' ? fn.name : ''
        if (name && isPlainObj(fn.parameters)) toolSchemasByName.set(schemaKey(name), fn.parameters)
        continue
      }
      const name = typeof entry.name === 'string' ? entry.name : ''
      if (entry.input_schema !== undefined && name && isPlainObj(entry.input_schema)) {
        toolSchemasByName.set(schemaKey(name), entry.input_schema)
      }
      if (entry.parameters !== undefined && name && isPlainObj(entry.parameters)) {
        toolSchemasByName.set(schemaKey(name), entry.parameters)
      }
    }
  }
  if (Array.isArray(body.functions)) {
    for (const fn of body.functions) {
      if (!isPlainObj(fn)) continue
      const name = typeof fn.name === 'string' ? fn.name : ''
      if (name && isPlainObj(fn.parameters)) toolSchemasByName.set(schemaKey(name), fn.parameters)
    }
  }
  return toolSchemasByName
}

function replayWireTurnIntoTracker(
  protocol,
  turn,
  allTurns,
  idx,
  tracker,
  { isRespCallType = null, isRespOutputType = null, inCallBatchRef = null } = {},
) {
  if (!isPlainObj(turn)) return
  if (protocol === 'anthropic') {
    if (turn.role === 'assistant') tracker.startNewAssistantBatch()
    if (!Array.isArray(turn.content)) return
    const reservedExactIds =
      turn.role === 'user'
        ? tracker.collectReservedIds(
            turn.content.filter((b) => isPlainObj(b) && b.type === 'tool_result').map((b) => b.tool_use_id),
          )
        : null
    for (const blk of turn.content) {
      if (!isPlainObj(blk)) continue
      if (blk.type === 'tool_use' && typeof blk.name === 'string') {
        const rawId = typeof blk.id === 'string' ? blk.id.trim() : ''
        tracker.registerCall({ id: rawId, name: blk.name, autoId: !rawId })
      } else if (blk.type === 'tool_result') {
        const rawUseId = typeof blk.tool_use_id === 'string' ? blk.tool_use_id.trim() : ''
        tracker.matchResult({ id: rawUseId, name: blk.name || '', reservedExactIds })
      }
    }
    return
  }
  if (protocol === 'openai-chat') {
    const role = typeof turn.role === 'string' ? turn.role.toLowerCase() : ''
    if (role === 'assistant') tracker.startNewAssistantBatch()
    if (Array.isArray(turn.tool_calls)) {
      for (const tc of turn.tool_calls) {
        if (!isPlainObj(tc)) continue
        const fnName = tc.function?.name || tc.custom?.name || tc.name || ''
        const rawId = typeof tc.id === 'string' ? tc.id.trim() : ''
        tracker.registerCall({ id: rawId, name: fnName, autoId: !rawId })
      }
    }
    if (isPlainObj(turn.function_call) && typeof turn.function_call.name === 'string') {
      tracker.registerCall({ id: '', name: turn.function_call.name, legacy: true })
    }
    if (role === 'tool' || role === 'function') {
      const batchToolIds = []
      for (let k = idx; k < allTurns.length; k += 1) {
        const km = allTurns[k]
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
        typeof turn.tool_call_id === 'string' && turn.tool_call_id.trim()
          ? turn.tool_call_id.trim()
          : typeof turn.id === 'string'
            ? turn.id.trim()
            : ''
      const rawToolName = typeof turn.name === 'string' ? turn.name.trim() : ''
      tracker.matchResult({ id: rawToolId, name: rawToolName, reservedExactIds })
    }
    return
  }
  if (protocol === 'openai-responses') {
    if (turn.type === 'input_text' || turn.type === 'input_file') {
      if (inCallBatchRef) inCallBatchRef.value = false
      return
    }
    if (isRespCallType && isRespCallType(turn.type)) {
      if (inCallBatchRef && !inCallBatchRef.value) {
        tracker.startNewAssistantBatch()
        inCallBatchRef.value = true
      }
      const rawCallId =
        typeof turn.call_id === 'string' && turn.call_id.trim()
          ? turn.call_id.trim()
          : typeof turn.id === 'string' && turn.id.trim()
            ? turn.id.trim()
            : ''
      const builtinName =
        turn.type === 'local_shell_call'
          ? 'local_shell'
          : turn.type === 'shell_call'
            ? 'shell'
            : turn.type === 'apply_patch_call'
              ? 'apply_patch'
              : turn.type === 'computer_call'
                ? 'computer'
                : turn.type === 'tool_search_call'
                  ? 'tool_search'
                  : turn.name || ''
      tracker.registerCall({ id: rawCallId, name: builtinName, autoId: !rawCallId })
      return
    }
    if (isRespOutputType && isRespOutputType(turn.type)) {
      if (inCallBatchRef) inCallBatchRef.value = false
      const rawOutId =
        typeof turn.call_id === 'string' && turn.call_id.trim()
          ? turn.call_id.trim()
          : typeof turn.id === 'string' && turn.id.trim()
            ? turn.id.trim()
            : ''
      const fallbackOutName =
        turn.type === 'local_shell_call_output'
          ? 'local_shell'
          : turn.type === 'shell_call_output'
            ? 'shell'
            : turn.type === 'apply_patch_call_output'
              ? 'apply_patch'
              : turn.type === 'computer_call_output'
                ? 'computer'
                : turn.type === 'tool_search_output'
                  ? 'tool_search'
                  : turn.name || ''
      const batchRespIds = []
      for (let k = idx; k < allTurns.length; k += 1) {
        const ki = allTurns[k]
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
      tracker.matchResult({ id: rawOutId, name: fallbackOutName, reservedExactIds })
      return
    }
    if (turn.type !== 'reasoning' && inCallBatchRef) inCallBatchRef.value = false
    return
  }
  if (protocol === 'gemini') {
    if (!Array.isArray(turn.parts)) return
    const roleLower = typeof turn.role === 'string' ? turn.role.toLowerCase() : ''
    const isModel = roleLower === 'model' || roleLower === 'assistant'
    if (isModel) tracker.startNewAssistantBatch()
    const reservedExactIds = !isModel
      ? tracker.collectReservedIds(
          turn.parts.map((part) => {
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
    for (const p of turn.parts) {
      if (!isPlainObj(p)) continue
      const rawFc = isPlainObj(p.functionCall) ? p.functionCall : isPlainObj(p.function_call) ? p.function_call : null
      if (rawFc && typeof rawFc.name === 'string') {
        const rawId = typeof rawFc.id === 'string' ? rawFc.id.trim() : ''
        tracker.registerCall({ id: rawId, name: rawFc.name, autoId: !rawId })
        continue
      }
      const rawFr = isPlainObj(p.functionResponse)
        ? p.functionResponse
        : isPlainObj(p.function_response)
          ? p.function_response
          : null
      if (rawFr) {
        const rawFrId = typeof rawFr.id === 'string' ? rawFr.id.trim() : ''
        const rawFrName = typeof rawFr.name === 'string' ? rawFr.name.trim() : ''
        tracker.matchResult({ id: rawFrId, name: rawFrName, reservedExactIds })
      }
    }
  }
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
    isCompact = false,
    observeUnknownFields = true,
    acpOverrides = null,
    targetProtocolCapabilities = null,
    model = null,
    publicModel = null,
    resolvedModel = null,
    prefixCacheKey = '',
    prefixCacheNow = Date.now(),
    prefixCacheLimits = null,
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
  let activeRules = appliedRules
  let activeScopes = scopesTouched
  let midTurnRemindersFolded = 0

  const withSegmentTelemetry = (fn) => {
    const segRules = new Set()
    const segScopes = new Set()
    const prevRules = activeRules
    const prevScopes = activeScopes
    activeRules = segRules
    activeScopes = segScopes
    try {
      const result = fn(segRules, segScopes)
      mergeRuleIds(prevRules, segRules)
      for (const s of segScopes) prevScopes.add(s)
      return { result, segRules, segScopes }
    } finally {
      activeRules = prevRules
      activeScopes = prevScopes
    }
  }

  const preset = normalizeCragGeminiPersonaPreset(policy?.preset)
  const isZeroPreset = preset === 'zero'
  const rawMode = normalizePromptNormalizationMode(policy?.normalization)
  const mode = isZeroPreset && rawMode === 'off' ? 'auto' : rawMode
  const inboundSystemMode = isZeroPreset
    ? 'default'
    : normalizeCragGeminiInboundSystemMode(policy?.inboundSystemMode ?? policy?.craggemini_inbound_system_mode)
  const rawSystemPlacement = normalizeCragGeminiSystemPlacement(
    policy?.systemPlacement ?? policy?.craggemini_system_placement,
  )
  const supportsAcpCustomAgent = Boolean(
    targetProtocolCapabilities?.acp_custom_agent_v1 || policy?.acpCustomAgentV1 || policy?.acp_custom_agent_v1,
  )
  const systemPlacementRequested = isZeroPreset ? 'system_prompt_append' : rawSystemPlacement
  const effectivePolicy = isZeroPreset
    ? {
        ...policy,
        inboundSystemMode: 'default',
        craggemini_inbound_system_mode: 'default',
        systemPlacement: 'system_prompt_append',
        craggemini_system_placement: 'system_prompt_append',
      }
    : policy
  const systemPromptTagSpec = buildSystemPromptTagSpec(policy?.systemPromptTag ?? policy?.craggemini_system_prompt_tag)
  const maxAttachedPromptBytes =
    Number.isInteger(policy?.maxAcpPromptTextBytes) && policy.maxAcpPromptTextBytes > 0
      ? policy.maxAcpPromptTextBytes
      : effectiveAcpPolicy.maxAcpPromptTextBytes
  const globalPrompt =
    typeof policy?.globalPrompt === 'string' ? stripIllegalControlChars(policy.globalPrompt).trim() : ''
  const rawWafConfig = normalizeGeminiWafSanitizerConfig(policy?.wafSanitizer ?? policy?.waf_sanitizer)
  const rawWafEnabled = rawWafConfig.enabled !== false
  const wafConfig = isZeroPreset
    ? {
        ...rawWafConfig,
        enabled: true,
        rewrite_agent_guidelines: true,
        ...(!rawWafEnabled ? { text_data_url_mode: 'keep', data_url_enabled: false } : {}),
      }
    : rawWafConfig
  const wafEnabled = wafConfig.enabled !== false
  const rawPreWafCliFamily = detectCliFamily({
    headers,
    systemText: extractTopLevelSystemForProtocol(protocol, rawBody).slice(0, 4000),
    firstUserText: '',
  })
  const compiledCustom = wafEnabled ? compileWafCustomRules(wafConfig.custom_rules) : []
  const promptCustomRules = compiledCustom.filter((r) => r.scope === 'all' || r.scope === 'prompt')
  const toolCustomRules = compiledCustom.filter((r) => r.scope === 'all' || r.scope === 'tools')
  const effectiveDataUrlMode = rawWafEnabled
    ? resolveEffectiveWafDataUrlMode(wafConfig.text_data_url_mode, { respectEnv: true })
    : 'keep'

  const promptCodemodeBudgetRef = { remaining: PI_CODEMODE_SCAN_MAX_CHARS }
  const deconflictHostTagsFlag = preset === 'official_full' || targetSupportsAcpAdmission === true
  const deconflictCallerHostTags = deconflictHostTagsFlag || systemPlacementRequested === 'contents'
  const getSystemOpts = () => ({
    mode,
    preset,
    deconflictHostTags: deconflictHostTagsFlag,
    appliedRules: activeRules,
    codemodeBudgetRef: promptCodemodeBudgetRef,
    wafConfig,
    customRules: promptCustomRules,
    customLocation: 'prompt',
  })
  let cachedPreNormGlobalBase = null
  const getPreNormGlobalBase = () => {
    if (cachedPreNormGlobalBase !== null) return cachedPreNormGlobalBase
    if (!globalPrompt) {
      cachedPreNormGlobalBase = ''
      return ''
    }
    const folded =
      rawWafEnabled && typeof globalPrompt === 'string'
        ? extractTextDataUrls(globalPrompt, { mode: effectiveDataUrlMode, attachable: false }).text
        : globalPrompt
    cachedPreNormGlobalBase = normalizeSystemText(folded, {
      ...getSystemOpts(),
      appliedRules: new Set(),
    }).trim()
    return cachedPreNormGlobalBase
  }
  let hadInboundSystem = false
  let agyCliAutoStripped = isAgyCliRequest({ headers, systemText: '' })
  let cleanedCallerSystem = ''
  let cleanedGlobalPrompt = ''
  const resolveStaticSystemPolicy = (rawInboundStatic) => {
    const callerRaw = splitLeadingGlobalPrompt(rawInboundStatic, globalPrompt, getPreNormGlobalBase())
    const trimmedRaw = typeof callerRaw === 'string' ? callerRaw.trim() : ''
    if (trimmedRaw) hadInboundSystem = true
    const policyRes = applyCragGeminiInboundSystemPolicy(callerRaw, effectivePolicy, { headers })
    if (policyRes.agyCliDetected) agyCliAutoStripped = true
    if (policyRes.changed || policyRes.stripped) {
      activeScopes.add('system')
      if (policyRes.mode === 'agy_cli_strip') {
        activeRules.add('inbound_system_agy_cli_strip')
      } else if (policyRes.mode === 'strict_pure') {
        activeRules.add('inbound_system_strict_pure')
      } else if (policyRes.mode === 'keyword_replace') {
        activeRules.add('inbound_system_keyword_replace')
        for (const rid of policyRes.appliedRuleIds) activeRules.add(`system_rule:${rid}`)
      }
    }
    return policyRes.text
  }
  const resolveClassifiedSystem = (rawInboundStatic, runWafTrack) => {
    const callerPolicyText = resolveStaticSystemPolicy(rawInboundStatic)
    let callerText = ''
    let globalText = ''
    let topLevelMerged = ''
    if (systemPlacementRequested === 'contents') {
      globalText = globalPrompt ? runWafTrack(globalPrompt, deconflictHostTagsFlag).trim() : ''
      callerText = callerPolicyText.trim() ? runWafTrack(callerPolicyText, deconflictCallerHostTags).trim() : ''
      topLevelMerged = mergeGlobalAndCallerSystemText(callerText, globalText)
    } else {
      const mergedInput = prependGlobalPromptIdempotent(callerPolicyText, globalPrompt, getSystemOpts())
      topLevelMerged = mergedInput.trim() ? runWafTrack(mergedInput, deconflictHostTagsFlag).trim() : ''
      callerText = callerPolicyText.trim() ? topLevelMerged : ''
      globalText = globalPrompt && !callerPolicyText.trim() ? topLevelMerged : ''
    }
    return { callerText, globalText, topLevelMerged }
  }
  const normalizeOpenAIWireImagePart = (part) => {
    if (!isPlainObj(part)) return part
    if (part.type === 'image_url') {
      if (typeof part.image_url === 'string') {
        const nextUrl = normalizeInlineImageDataUrl(part.image_url, 'image/png')
        return nextUrl !== part.image_url ? { ...part, image_url: nextUrl } : part
      }
      if (isPlainObj(part.image_url) && typeof part.image_url.url === 'string') {
        const nextUrl = normalizeInlineImageDataUrl(part.image_url.url, 'image/png')
        return nextUrl !== part.image_url.url ? { ...part, image_url: { ...part.image_url, url: nextUrl } } : part
      }
      return part
    }
    if (part.type === 'input_image' || part.type === 'output_image') {
      if (typeof part.image_url === 'string') {
        const nextUrl = normalizeInlineImageDataUrl(part.image_url, 'image/png')
        return nextUrl !== part.image_url ? { ...part, image_url: nextUrl } : part
      }
      if (isPlainObj(part.image_url) && typeof part.image_url.url === 'string') {
        const nextUrl = normalizeInlineImageDataUrl(part.image_url.url, 'image/png')
        return nextUrl !== part.image_url.url ? { ...part, image_url: { ...part.image_url, url: nextUrl } } : part
      }
      if (typeof part.url === 'string') {
        const nextUrl = normalizeInlineImageDataUrl(part.url, 'image/png')
        return nextUrl !== part.url ? { ...part, url: nextUrl } : part
      }
      return part
    }
    return part
  }

  const normalizeGeminiWireInlinePart = (part) => {
    if (!isPlainObj(part)) return part
    const key = isPlainObj(part.inlineData) ? 'inlineData' : isPlainObj(part.inline_data) ? 'inline_data' : null
    if (!key) return part
    const inner = part[key]
    const mimeKey = inner.mimeType !== undefined ? 'mimeType' : inner.mime_type !== undefined ? 'mime_type' : null
    const nextMime = mimeKey ? normalizeGeminiMediaMime(inner[mimeKey]) : undefined
    const canonical = typeof inner.data === 'string' ? canonicalizeInlineBase64(inner.data) : null
    const nextData = canonical ?? inner.data
    if ((mimeKey && nextMime !== inner[mimeKey]) || nextData !== inner.data) {
      return {
        ...part,
        [key]: {
          ...inner,
          ...(mimeKey ? { [mimeKey]: nextMime } : {}),
          data: nextData,
        },
      }
    }
    return part
  }

  const dataUrlAttachState = { attached: new Map(), attachedChars: 0 }
  const isAntigravityAttachableMime = (mime) => isSupportedGeminiInlineBinaryMime(mime, { target: 'antigravity' })
  const recordDataUrlChange = () => {
    activeRules.add('waf_text_data_url')
    activeScopes.add('data_urls')
  }
  const collapseWireDataUrlsInText = (text) => {
    if (!rawWafEnabled || typeof text !== 'string' || !text) return text
    const res = extractTextDataUrls(text, { mode: effectiveDataUrlMode, attachable: false })
    if (res.changed) recordDataUrlChange()
    return res.text
  }
  const collapseWireDataUrlsInValue = (value) => {
    if (!rawWafEnabled || value == null) return value
    const res = collapseTextDataUrlsInValue(value, { mode: effectiveDataUrlMode })
    if (res.changed) recordDataUrlChange()
    return res.value
  }
  const extractWireUserDataUrls = (text) => {
    if (!rawWafEnabled || typeof text !== 'string' || !text) {
      return { text: typeof text === 'string' ? text : '', changed: false, media: [] }
    }
    const res = extractTextDataUrls(text, {
      mode: effectiveDataUrlMode,
      attachable: true,
      state: dataUrlAttachState,
      allowMime: isAntigravityAttachableMime,
    })
    if (res.changed) recordDataUrlChange()
    return res
  }
  const canCleanToolOutputBilling = () => wafEnabled && wafConfig.strip_billing_headers !== false && !agyCliAutoStripped
  const recordToolOutputBillingClean = () => {
    activeRules.add('waf_billing_header')
    activeRules.add('waf_tool_output_billing')
    activeRules.add('billing_header')
    activeScopes.add(mode === 'off' ? 'contents_hygiene' : 'contents_waf')
  }
  const cleanWireToolOutputText = (str) => {
    if (!canCleanToolOutputBilling() || typeof str !== 'string' || !hasToolOutputBillingSuspect(str)) return str
    const res = cleanToolOutputBillingValue(str, { depth: 0, maxDepth: 8 })
    if (res.changed) recordToolOutputBillingClean()
    return res.value
  }
  const cleanWireToolOutputObj = (val) => {
    if (!canCleanToolOutputBilling() || val == null) return val
    const res = cleanToolOutputBillingValue(val, { depth: 0, maxDepth: 8 })
    if (res.changed) recordToolOutputBillingClean()
    return res.value
  }

  const runWireTextWaf = (rawText, deconflictTags) => {
    if (!rawText || !rawText.trim()) return ''
    const foldedStatic = collapseWireDataUrlsInText(rawText)
    return normalizeSystemText(foldedStatic, {
      ...getSystemOpts(),
      deconflictHostTags: deconflictTags,
    }).trim()
  }

  // 0. Deep-clean Cherry Studio `"[undefined]"` placeholder keys before canonicalization
  const undefCleaned = rawWafEnabled ? deepCleanUndefined(rawBody, 0) : rawBody
  if (undefCleaned !== rawBody) {
    appliedRules.add('waf_deep_clean_undefined')
    scopesTouched.add('undefined')
  }
  const effectiveIsCompact =
    Boolean(isCompact) || hasCompactRequestHeader(headers) || isCompactInboundPayload(undefCleaned)
  const hasLeadingAttachedInTurn1 = hasAttachedSystemBlockInTurn1(protocol, undefCleaned, systemPromptTagSpec)
  if (hasLeadingAttachedInTurn1) hadInboundSystem = true

  // 1. Recursive `cache_control` stripping + counting (copy-on-write)
  const cacheStats = { count: 0 }
  let out = { ...stripCacheControlDeep(undefCleaned, cacheStats) }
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

  // 2b. Diff-only multi-turn prefix cache preparation (`agy` CLI 100% exempt)
  const hasInlineAnthropicTools = protocol === 'anthropic' && hasAnthropicInlineToolDirectives(out.messages)
  const peekedStatic = peekWireStaticSystemInfo(protocol, out)
  const peekedCallerRaw = splitLeadingGlobalPrompt(peekedStatic.staticRaw, globalPrompt, getPreNormGlobalBase())
  const isAgyCliExempt = agyCliAutoStripped || isAgyCliRequest({ headers, systemText: peekedCallerRaw })
  const hasDataUrlSuspect = hasWireDataUrlSuspectInValue(undefCleaned)
  const activeWireCacheKey =
    !isAgyCliExempt &&
    typeof prefixCacheKey === 'string' &&
    prefixCacheKey.trim() &&
    undefCleaned === rawBody &&
    !hasDataUrlSuspect &&
    !hasInlineAnthropicTools
      ? prefixCacheKey.trim()
      : ''

  const hasWireTools =
    out.tools !== undefined ||
    out.functions !== undefined ||
    out.tool_choice !== undefined ||
    out.toolConfig !== undefined ||
    out.tool_config !== undefined
  const rawWireToolsInput =
    activeWireCacheKey && hasWireTools
      ? {
          tools: out.tools ?? null,
          functions: out.functions ?? null,
          tool_choice: out.tool_choice ?? null,
          toolConfig: out.toolConfig ?? null,
          tool_config: out.tool_config ?? null,
        }
      : null
  const wireToolsDigest = rawWireToolsInput ? computeSegmentDigest(rawWireToolsInput) : null
  const hasWireSystemInput = Boolean(peekedStatic.staticRaw || globalPrompt || peekedStatic.leadIdx > 0)
  const rawWireSystemInput =
    activeWireCacheKey && hasWireSystemInput
      ? {
          protocol,
          staticRaw: peekedStatic.staticRaw,
          globalPrompt,
          leadIdxGt0: peekedStatic.leadIdx > 0,
          rawInstructionsTrim: peekedStatic.rawInstructionsTrim,
          topSys: peekedStatic.topSys,
        }
      : null
  const wireSystemDigest = rawWireSystemInput ? computeSegmentDigest(rawWireSystemInput) : null
  const wirePolicyDigest = activeWireCacheKey
    ? computePolicyDigest({
        protocol,
        mode,
        preset,
        inboundSystemMode,
        systemPlacement: systemPlacementRequested,
        maxAttachedPromptBytes,
        isCompact: effectiveIsCompact,
        hasLeadingAttachedInTurn1,
        globalPrompt,
        systemPromptRules: policy?.systemPromptRules ?? policy?.craggemini_system_prompt_rules ?? [],
        wafConfig,
        effectiveDataUrlMode,
        targetSupportsAcpAdmission,
        escapeSlashes,
        extraDecodableTextMimes: [...extraDecodableTextMimes],
      })
    : ''
  const preparedWire = activeWireCacheKey
    ? prepareSanitizerPrefix(`gemini_wire:${protocol}`, activeWireCacheKey, {
        systemDigest: wireSystemDigest,
        toolsDigest: wireToolsDigest,
        turnDigests: [],
        policyDigest: wirePolicyDigest,
        initialState: { codemodeRemaining: PI_CODEMODE_SCAN_MAX_CHARS },
        now: prefixCacheNow,
        limits: prefixCacheLimits,
      })
    : null

  let wireSysHit = false
  let wireToolsHit = false
  let wireTurnsReused = 0
  let wireTurnsScanned = 0

  const runWireTextSystemSegment = (joinedStatic, baselineTrim, extraChanged = false) => {
    if (preparedWire?.systemHit && wireSystemDigest) {
      wireSysHit = true
      const hit = preparedWire.systemHit
      const topText = hit.mode === 'passthrough' ? joinedStatic.trim() : (hit.sanitized?.text ?? '')
      hadInboundSystem =
        Boolean(hit.stateAfter?.hadInboundSystem ?? Boolean(joinedStatic.trim())) || hasLeadingAttachedInTurn1
      cleanedCallerSystem =
        hit.stateAfter?.callerText !== undefined
          ? hit.stateAfter.callerText
          : hit.mode === 'passthrough'
            ? joinedStatic.trim()
            : ''
      cleanedGlobalPrompt = hit.stateAfter?.globalText ?? ''
      promptCodemodeBudgetRef.remaining = hit.stateAfter?.codemodeRemaining ?? promptCodemodeBudgetRef.remaining
      mergeRuleIds(appliedRules, hit.rulesApplied)
      for (const s of hit.scopesTouched || []) scopesTouched.add(s)
      preparedWire.commitBuilder.setSystem(hit)
      return topText
    }
    const sysRun = withSegmentTelemetry((_r, segScopes) => {
      const res = resolveClassifiedSystem(joinedStatic, runWireTextWaf)
      if (res.topLevelMerged !== baselineTrim || extraChanged) segScopes.add('system')
      return res
    })
    const topText = sysRun.result.topLevelMerged
    cleanedCallerSystem = sysRun.result.callerText
    cleanedGlobalPrompt = sysRun.result.globalText
    if (preparedWire && wireSystemDigest) {
      const sysChanged = topText !== baselineTrim || extraChanged
      const sysRec = buildSegmentRecord({
        rawDigest: wireSystemDigest,
        rawValue: rawWireSystemInput,
        sanitizedValue: sysChanged ? { text: topText } : rawWireSystemInput,
        changed: sysChanged,
        stateIn: { codemodeRemaining: PI_CODEMODE_SCAN_MAX_CHARS },
        stateAfter: {
          codemodeRemaining: promptCodemodeBudgetRef.remaining,
          hadInboundSystem: hadInboundSystem ? 1 : 0,
          callerText: cleanedCallerSystem,
          globalText: cleanedGlobalPrompt,
        },
        rulesApplied: sysRun.segRules,
        scopesTouched: sysRun.segScopes,
        maxEntryBytes: preparedWire.commitBuilder.maxEntryBytes,
      })
      preparedWire.commitBuilder.setSystem(sysRec)
    }
    return topText
  }

  // 3. Normalize client tool schemas & descriptions + record original schemas for `toolSummary` restore
  let toolSchemasByName
  if (preparedWire?.toolsHit && wireToolsDigest) {
    wireToolsHit = true
    const hit = preparedWire.toolsHit
    toolSchemasByName = collectWireToolSchemasOnly(protocol, out)
    if (hit.mode === 'override' && isPlainObj(hit.sanitized)) {
      const nextOut = { ...out }
      delete nextOut.tool_config
      if (hit.sanitized.hasTools) nextOut.tools = hit.sanitized.tools
      else delete nextOut.tools
      if (hit.sanitized.hasFunctions) nextOut.functions = hit.sanitized.functions
      else delete nextOut.functions
      if (hit.sanitized.hasToolChoice) nextOut.tool_choice = hit.sanitized.tool_choice
      else delete nextOut.tool_choice
      if (hit.sanitized.hasToolConfig) nextOut.toolConfig = hit.sanitized.toolConfig
      else delete nextOut.toolConfig
      out = nextOut
    }
    mergeRuleIds(appliedRules, hit.rulesApplied)
    for (const s of hit.scopesTouched || []) scopesTouched.add(s)
    if (hit.stateAfter?.strippedAdvisor) strippedFields.add('tools.advisor')
    preparedWire.commitBuilder.setTools(hit)
  } else {
    const preToolsOut = out
    const localToolRules = new Set()
    const localToolScopes = new Set()
    const localToolStripped = new Set()
    const toolNorm = normalizeClientToolsForAntigravity(out, {
      protocol,
      mode,
      appliedRules: localToolRules,
      scopesTouched: localToolScopes,
      strippedFields: localToolStripped,
      wafConfig,
      toolCustomRules,
    })
    out = toolNorm.body
    toolSchemasByName = toolNorm.toolSchemasByName
    mergeRuleIds(appliedRules, localToolRules)
    for (const s of localToolScopes) scopesTouched.add(s)
    for (const sf of localToolStripped) strippedFields.add(sf)
    if (preparedWire && wireToolsDigest) {
      const toolsChanged = out !== preToolsOut
      const tlRec = buildSegmentRecord({
        rawDigest: wireToolsDigest,
        rawValue: rawWireToolsInput,
        sanitizedValue: toolsChanged
          ? {
              hasTools: out.tools !== undefined,
              tools: out.tools,
              hasFunctions: out.functions !== undefined,
              functions: out.functions,
              hasToolChoice: out.tool_choice !== undefined,
              tool_choice: out.tool_choice,
              hasToolConfig: out.toolConfig !== undefined,
              toolConfig: out.toolConfig,
            }
          : rawWireToolsInput,
        changed: toolsChanged,
        stateAfter: localToolStripped.has('tools.advisor') ? { strippedAdvisor: 1 } : null,
        rulesApplied: localToolRules,
        scopesTouched: localToolScopes,
        maxEntryBytes: preparedWire.commitBuilder.maxEntryBytes,
      })
      preparedWire.commitBuilder.setTools(tlRec)
    }
  }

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
          appliedRules: activeRules,
          scopesTouched: activeScopes,
          strippedFields,
          wafConfig,
          toolCustomRules,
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
    // Apply mutations and rewrite history in order, before system folding (copy-on-write).
    const rawMsgs = (Array.isArray(out.messages) ? out.messages : []).map((m) => {
      if (!isPlainObj(m) || !Array.isArray(m.content)) return m
      let cChanged = false
      const nextC = m.content.map((blk) => {
        const directive = normalizeInlineDirectiveBlock(blk)
        if (directive) {
          if (directive !== blk) cChanged = true
          return directive
        }
        if (blk?.type === 'tool_use' && typeof blk.name === 'string' && isPlainObj(blk.input)) {
          const input = rewriteSerializedToolArgs(blk.input, toolSchemasByName.get(blk.name))
          if (input !== blk.input) {
            cChanged = true
            return { ...blk, input }
          }
        }
        return blk
      })
      return cChanged ? { ...m, content: nextC } : m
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

    const joinedAnthropicStatic = staticParts.join('\n\n')
    finalStaticSystemText = runWireTextSystemSegment(joinedAnthropicStatic, joinedAnthropicStatic.trim(), leadIdx > 0)
    if (finalStaticSystemText) out.system = finalStaticSystemText
    else delete out.system

    // Fold mid-conversation system/developer messages into adjacent user turns (prefix-stable)
    const slicedMsgs = [...leadingDirectiveMsgs, ...rawMsgs.slice(leadIdx)]
    const foldedMsgs = []
    const foldedReminderBlocks = new WeakSet()
    const buildAnthropicReminderBlocks = (reminders) =>
      reminders.map((r) => {
        const block = { type: 'text', text: r }
        foldedReminderBlocks.add(block)
        return block
      })
    let pendingReminders = []
    const prependAnthropicReminders = (msgContent, reminders) => {
      const remBlocks = buildAnthropicReminderBlocks(reminders)
      if (typeof msgContent === 'string') {
        return [...remBlocks, ...(msgContent ? [{ type: 'text', text: msgContent }] : [])]
      }
      if (Array.isArray(msgContent)) return [...remBlocks, ...msgContent]
      return remBlocks
    }
    const appendAnthropicReminders = (msgContent, reminders) => {
      const remBlocks = buildAnthropicReminderBlocks(reminders)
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
          if (inboundSystemMode === 'strict_pure' || agyCliAutoStripped) {
            scopesTouched.add('system')
            appliedRules.add(agyCliAutoStripped ? 'inbound_system_agy_cli_strip' : 'inbound_system_strict_pure')
          } else {
            const wrapped = wrapMidTurnSystemReminder(split.texts.join('\n\n'), {
              mode,
              appliedRules,
              scopesTouched,
              codemodeBudgetRef: promptCodemodeBudgetRef,
              wafConfig,
              customRules: promptCustomRules,
              dataUrlMode: effectiveDataUrlMode,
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
          foldedMsgs.push({ role: 'user', content: buildAnthropicReminderBlocks(pendingReminders) })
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
        foldedMsgs.push({ role: 'user', content: buildAnthropicReminderBlocks(pendingReminders) })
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
    const wireBoundary = resolveWireLeadingInjectionBoundary('anthropic', foldedMsgs, {
      extraDecodableTextMimes,
      foldedReminderBlocks,
    })
    const canCacheTurns =
      Boolean(preparedWire) &&
      !agyCliAutoStripped &&
      midTurnRemindersFolded === 0 &&
      leadingDirectiveMsgs.length === 0 &&
      wireBoundary.firstModelIdx < foldedMsgs.length
    const turnDigests = canCacheTurns ? foldedMsgs.map((m) => computeSegmentDigest(m)) : []
    const turnMatch = canCacheTurns
      ? preparedWire.resolveTurnPrefix({ codemodeRemaining: promptCodemodeBudgetRef.remaining }, turnDigests)
      : { matchedTurnCount: 0, matchedTurns: [] }
    let effectiveMatched = turnMatch.matchedTurnCount
    if (effectiveMatched > 0 && effectiveMatched < wireBoundary.firstModelIdx) effectiveMatched = 0
    wireTurnsReused = effectiveMatched
    wireTurnsScanned = foldedMsgs.length - effectiveMatched

    let seenFirstUser = false
    for (let msgIdx = 0; msgIdx < effectiveMatched; msgIdx += 1) {
      const rec = turnMatch.matchedTurns[msgIdx]
      const rawM = foldedMsgs[msgIdx]
      const outTurn = materializeCachedSegment(rec, rawM)
      mappedMsgs[msgIdx] = outTurn
      if (rawM?.role === 'user') {
        seenFirstUser = true
        if (!firstUserSample) firstUserSample = extractTextFromGenericContent(rawM.content).slice(0, 2000)
      }
      replayWireTurnIntoTracker('anthropic', outTurn, foldedMsgs, msgIdx, tracker)
      promptCodemodeBudgetRef.remaining = rec.stateAfter?.codemodeRemaining ?? promptCodemodeBudgetRef.remaining
      mergeRuleIds(appliedRules, rec.rulesApplied)
      for (const s of rec.scopesTouched || []) scopesTouched.add(s)
      preparedWire.commitBuilder.addTurn(rec)
    }

    for (let msgIdx = effectiveMatched; msgIdx < foldedMsgs.length; msgIdx += 1) {
      const m = foldedMsgs[msgIdx]
      if (!isPlainObj(m)) {
        mappedMsgs[msgIdx] = m
        if (canCacheTurns) preparedWire.commitBuilder.stopTurns()
        continue
      }
      const turnStateIn = { codemodeRemaining: promptCodemodeBudgetRef.remaining }
      let turnBrokeCache = false
      const turnRun = withSegmentTelemetry(() => {
        const isUser = m.role === 'user'
        const isAssistant = m.role === 'assistant'
        const isTool = m.role === 'tool' || m.role === 'function'
        const isHistoricalTurn = msgIdx < foldedMsgs.length - 1
        if (isAssistant) tracker.startNewAssistantBatch()
        const isFirstUserNoSystem = isUser && !seenFirstUser && !hadInboundSystem
        const isPrecedingUserTurn =
          isUser && msgIdx < wireBoundary.firstModelIdx && msgIdx < wireBoundary.boundary.turnIdx
        if (isUser) {
          seenFirstUser = true
          if (!firstUserSample) firstUserSample = extractTextFromGenericContent(m.content).slice(0, 2000)
        }
        const formatTurnText = (rawStr, partIdx = 0) => {
          if (isUser) {
            const isLeadingPartInTurn =
              msgIdx < wireBoundary.firstModelIdx &&
              msgIdx === wireBoundary.boundary.turnIdx &&
              wireBoundary.boundary.partIdx !== null &&
              partIdx < wireBoundary.boundary.partIdx
            const isAnchoredPartInTurn =
              msgIdx < wireBoundary.firstModelIdx &&
              msgIdx === wireBoundary.boundary.turnIdx &&
              (wireBoundary.boundary.partIdx === null || partIdx === wireBoundary.boundary.partIdx)
            return cleanTurnUserString(rawStr, {
              isFirstUserNoSystem,
              mode,
              preset,
              appliedRules: activeRules,
              scopesTouched: activeScopes,
              escapeSlashes,
              codemodeBudgetRef: promptCodemodeBudgetRef,
              skipContentsSystemWaf: agyCliAutoStripped,
              isLeadingSystemScope: isPrecedingUserTurn || isLeadingPartInTurn,
              isPrecedingUserTurn,
              isAnchoredScope: isAnchoredPartInTurn,
              wafConfig,
              customRules: promptCustomRules,
              tagSpec: systemPromptTagSpec,
            })
          }
          if (isAssistant) {
            return cleanTurnModelString(rawStr, {
              mode,
              appliedRules: activeRules,
              scopesTouched: activeScopes,
              codemodeBudgetRef: promptCodemodeBudgetRef,
              wafConfig,
              customRules: promptCustomRules,
            })
          }
          const ctrlCleaned = stripIllegalControlChars(rawStr)
          return isTool ? cleanWireToolOutputText(ctrlCleaned) : ctrlCleaned
        }

        if (typeof m.content === 'string') {
          if (isUser) {
            const extracted = extractWireUserDataUrls(m.content)
            const nextText = formatTurnText(extracted.text, 0)
            if (extracted.media.length > 0) {
              turnBrokeCache = true
              return {
                ...m,
                content: [
                  { type: 'text', text: nextText },
                  ...extracted.media.map((media) => buildWireImageBlock(protocol, media)),
                ],
              }
            }
            return nextText === m.content ? m : { ...m, content: nextText }
          }
          const nextText = formatTurnText(collapseWireDataUrlsInText(m.content), 0)
          return nextText === m.content ? m : { ...m, content: nextText }
        }
        if (Array.isArray(m.content)) {
          const reservedExactIds = isUser
            ? tracker.collectReservedIds(
                m.content.filter((b) => isPlainObj(b) && b.type === 'tool_result').map((b) => b.tool_use_id),
              )
            : null
          let contentChanged = false
          const nextContent = []
          const pushDecodedAnthropicText = (rawText, partIdx) => {
            if (isUser) {
              const extracted = extractWireUserDataUrls(rawText)
              if (extracted.media.length > 0) turnBrokeCache = true
              nextContent.push({ type: 'text', text: formatTurnText(extracted.text, partIdx) })
              for (const media of extracted.media) nextContent.push(buildWireImageBlock(protocol, media))
            } else {
              nextContent.push({ type: 'text', text: formatTurnText(collapseWireDataUrlsInText(rawText), partIdx) })
            }
          }
          for (let partIdx = 0; partIdx < m.content.length; partIdx += 1) {
            const blk = m.content[partIdx]
            if (!isPlainObj(blk)) {
              nextContent.push(blk)
              continue
            }
            if (blk.type === 'tool_addition') {
              turnBrokeCache = true
              nextContent.push(blk)
              continue
            }
            if (blk.type === 'image') {
              const normImg = normalizeAnthropicImageBlock(blk)
              if (normImg !== blk) contentChanged = true
              nextContent.push(normImg)
              continue
            }
            if (blk.type === 'document' && isPlainObj(blk.source)) {
              if (blk.source.type === 'content' && Array.isArray(blk.source.content)) {
                contentChanged = true
                for (const sub of blk.source.content) {
                  if (isPlainObj(sub) && sub.type === 'text' && typeof sub.text === 'string') {
                    pushDecodedAnthropicText(sub.text, partIdx)
                  } else if (isPlainObj(sub) && sub.type === 'image') {
                    nextContent.push(normalizeAnthropicImageBlock(sub))
                  } else if (isPlainObj(sub) && sub.type === 'document' && isPlainObj(sub.source)) {
                    const subDecoded = decodeAnthropicDocText(sub.source)
                    if (subDecoded !== null) pushDecodedAnthropicText(subDecoded || '.', partIdx)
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
                pushDecodedAnthropicText(decodedDoc || '.', partIdx)
                continue
              }
            }
            if (blk.type === 'thinking' && typeof blk.thinking === 'string') {
              if (typeof blk.signature === 'string' && blk.signature) {
                nextContent.push(blk)
                continue
              }
              const cleanThinking = stripIllegalControlChars(blk.thinking)
              if (cleanThinking !== blk.thinking) {
                contentChanged = true
                nextContent.push({ ...blk, thinking: cleanThinking })
                continue
              }
            } else if (blk.type === 'text' && typeof blk.text === 'string') {
              if (isUser) {
                const extracted = extractWireUserDataUrls(blk.text)
                const nextText = formatTurnText(extracted.text, partIdx)
                if (nextText !== blk.text || extracted.media.length > 0) {
                  if (extracted.media.length > 0) turnBrokeCache = true
                  contentChanged = true
                  nextContent.push(nextText === blk.text ? blk : { ...blk, text: nextText })
                  for (const media of extracted.media) nextContent.push(buildWireImageBlock(protocol, media))
                  continue
                }
              } else {
                const nextText = formatTurnText(collapseWireDataUrlsInText(blk.text), partIdx)
                if (nextText !== blk.text) {
                  contentChanged = true
                  nextContent.push({ ...blk, text: nextText })
                  continue
                }
              }
            } else if (blk.type === 'tool_use' && typeof blk.name === 'string') {
              const nextBlk = blk
              const rawId = typeof blk.id === 'string' ? blk.id.trim() : ''
              const autoId = !rawId
              if (autoId) turnBrokeCache = true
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
                const cleanOut = cleanWireToolOutputText(
                  stripIllegalControlChars(collapseWireDataUrlsInText(blk.content)),
                )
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
                  if (typeof sub === 'string') {
                    const cleanStr = cleanWireToolOutputText(stripIllegalControlChars(collapseWireDataUrlsInText(sub)))
                    if (!cleanStr.trim() && sub.trim()) {
                      subChanged = true
                      continue
                    }
                    textPieces.push(cleanStr)
                    if (cleanStr !== sub) {
                      subChanged = true
                      nextSub.push(cleanStr)
                      continue
                    }
                  } else if (isPlainObj(sub) && sub.type === 'document' && isPlainObj(sub.source)) {
                    const decodedSub = decodeAnthropicDocText(sub.source)
                    if (decodedSub !== null) {
                      subChanged = true
                      const cleanDoc =
                        cleanWireToolOutputText(stripIllegalControlChars(collapseWireDataUrlsInText(decodedSub))) || '.'
                      textPieces.push(cleanDoc)
                      nextSub.push({ type: 'text', text: cleanDoc })
                      continue
                    }
                    preservedMediaSubs.push(sub)
                  } else if (isPlainObj(sub) && sub.type === 'image') {
                    const normSub = normalizeAnthropicImageBlock(sub)
                    if (normSub !== sub) subChanged = true
                    preservedMediaSubs.push(normSub)
                    nextSub.push(normSub)
                    continue
                  } else if (isPlainObj(sub) && sub.type === 'tool_reference' && typeof sub.tool_name === 'string') {
                    subChanged = true
                    const line = `Tool reference: ${sub.tool_name}`
                    textPieces.push(line)
                    nextSub.push({ type: 'text', text: line })
                    continue
                  } else if (isPlainObj(sub) && typeof sub.text === 'string') {
                    const cleanSub = cleanWireToolOutputText(
                      stripIllegalControlChars(collapseWireDataUrlsInText(sub.text)),
                    )
                    if (!cleanSub.trim() && sub.text.trim()) {
                      subChanged = true
                      continue
                    }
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
              } else if (isPlainObj(blk.content)) {
                if (blk.content.type === 'image' || blk.content.type === 'document') {
                  const normSingle =
                    blk.content.type === 'image' ? normalizeAnthropicImageBlock(blk.content) : blk.content
                  preservedMediaSubs.push(normSingle)
                  if (normSingle !== blk.content) {
                    contentChanged = true
                    nextBlk = { ...nextBlk, content: normSingle }
                  }
                  extractedText = ''
                } else {
                  const collapsedObj = cleanWireToolOutputObj(collapseWireDataUrlsInValue(blk.content))
                  if (collapsedObj !== blk.content) {
                    contentChanged = true
                    nextBlk = { ...nextBlk, content: collapsedObj }
                  }
                  extractedText = JSON.stringify(collapsedObj)
                }
              }
              const rawUseId = typeof nextBlk.tool_use_id === 'string' ? nextBlk.tool_use_id.trim() : ''
              const match = tracker.matchResult({ id: rawUseId, name: nextBlk.name || '', reservedExactIds })
              if (match) {
                if (match.rewroteCall) turnBrokeCache = true
                if (match.canonicalId && match.canonicalId !== nextBlk.tool_use_id) {
                  contentChanged = true
                  nextBlk = { ...nextBlk, tool_use_id: match.canonicalId }
                }
                nextContent.push(nextBlk)
                continue
              }
              turnBrokeCache = true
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
              return { ...m, content: filtered }
            }
          }
          return contentChanged ? { ...m, content: nextContent } : m
        }
        return m
      })
      mappedMsgs[msgIdx] = turnRun.result
      if (canCacheTurns) {
        if (turnBrokeCache) {
          preparedWire.commitBuilder.stopTurns()
        } else {
          const rec = buildSegmentRecord({
            rawDigest: turnDigests[msgIdx],
            rawValue: m,
            sanitizedValue: turnRun.result,
            changed: turnRun.result !== m,
            stateIn: turnStateIn,
            stateAfter: { codemodeRemaining: promptCodemodeBudgetRef.remaining },
            rulesApplied: turnRun.segRules,
            scopesTouched: turnRun.segScopes,
            maxEntryBytes: preparedWire.commitBuilder.maxEntryBytes,
          })
          preparedWire.commitBuilder.addTurn(rec)
        }
      }
    }
    preparedWire?.commitBuilder.recordTurnMetrics(wireTurnsReused, wireTurnsScanned)
    out.messages = mappedMsgs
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

    const joinedChatStatic = staticParts.join('\n\n')
    finalStaticSystemText = runWireTextSystemSegment(joinedChatStatic, joinedChatStatic.trim(), false)

    const slicedMsgs = rawMsgs.slice(leadIdx)
    const foldedMsgs = []
    const foldedReminderBlocks = new WeakSet()
    let pendingReminders = []
    const mergeChatReminder = (msgContent, reminders, prepend) => {
      const joined = reminders.join('\n\n')
      if (typeof msgContent === 'string' || msgContent == null) {
        const base = msgContent || ''
        return base ? (prepend ? `${joined}\n\n${base}` : `${base}\n\n${joined}`) : joined
      }
      if (Array.isArray(msgContent)) {
        const remParts = reminders.map((r) => {
          const part = { type: 'text', text: r }
          foldedReminderBlocks.add(part)
          return part
        })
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
        if (inboundSystemMode === 'strict_pure' || agyCliAutoStripped) {
          scopesTouched.add('system')
          appliedRules.add(agyCliAutoStripped ? 'inbound_system_agy_cli_strip' : 'inbound_system_strict_pure')
          continue
        }
        const wrapped = wrapMidTurnSystemReminder(extractTextFromGenericContent(m.content), {
          mode,
          appliedRules,
          scopesTouched,
          codemodeBudgetRef: promptCodemodeBudgetRef,
          wafConfig,
          customRules: promptCustomRules,
          dataUrlMode: effectiveDataUrlMode,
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
    const wireBoundary = resolveWireLeadingInjectionBoundary('openai-chat', foldedMsgs, {
      extraDecodableTextMimes,
      foldedReminderBlocks,
    })
    const canCacheTurns =
      Boolean(preparedWire) &&
      !agyCliAutoStripped &&
      midTurnRemindersFolded === 0 &&
      wireBoundary.firstModelIdx < foldedMsgs.length
    const turnDigests = canCacheTurns ? foldedMsgs.map((m) => computeSegmentDigest(m)) : []
    const turnMatch = canCacheTurns
      ? preparedWire.resolveTurnPrefix({ codemodeRemaining: promptCodemodeBudgetRef.remaining }, turnDigests)
      : { matchedTurnCount: 0, matchedTurns: [] }
    let effectiveMatched = turnMatch.matchedTurnCount
    if (effectiveMatched > 0 && effectiveMatched < wireBoundary.firstModelIdx) effectiveMatched = 0
    wireTurnsReused = effectiveMatched
    wireTurnsScanned = foldedMsgs.length - effectiveMatched

    let seenFirstUser = false
    for (let msgIdx = 0; msgIdx < effectiveMatched; msgIdx += 1) {
      const rec = turnMatch.matchedTurns[msgIdx]
      const rawM = foldedMsgs[msgIdx]
      const outTurn = materializeCachedSegment(rec, rawM)
      cleanedTurns[msgIdx] = outTurn
      const rLower = typeof rawM?.role === 'string' ? rawM.role.toLowerCase() : ''
      if (rLower === 'user') {
        seenFirstUser = true
        if (!firstUserSample) firstUserSample = extractTextFromGenericContent(rawM.content).slice(0, 2000)
      }
      replayWireTurnIntoTracker('openai-chat', outTurn, foldedMsgs, msgIdx, tracker)
      promptCodemodeBudgetRef.remaining = rec.stateAfter?.codemodeRemaining ?? promptCodemodeBudgetRef.remaining
      mergeRuleIds(appliedRules, rec.rulesApplied)
      for (const s of rec.scopesTouched || []) scopesTouched.add(s)
      preparedWire.commitBuilder.addTurn(rec)
    }

    for (let msgIdx = effectiveMatched; msgIdx < foldedMsgs.length; msgIdx += 1) {
      const m = foldedMsgs[msgIdx]
      if (!isPlainObj(m)) {
        cleanedTurns[msgIdx] = m
        if (canCacheTurns) preparedWire.commitBuilder.stopTurns()
        continue
      }
      const turnStateIn = { codemodeRemaining: promptCodemodeBudgetRef.remaining }
      let turnBrokeCache = false
      const turnRun = withSegmentTelemetry(() => {
        const role = typeof m.role === 'string' ? m.role.toLowerCase() : ''
        const isUser = role === 'user'
        const isAssistant = role === 'assistant'
        const isTool = role === 'tool' || role === 'function'
        if (isAssistant) tracker.startNewAssistantBatch()
        const isFirstUserNoSystem = isUser && !seenFirstUser && !hadInboundSystem
        const isPrecedingUserTurn =
          isUser && msgIdx < wireBoundary.firstModelIdx && msgIdx < wireBoundary.boundary.turnIdx
        if (isUser) {
          seenFirstUser = true
          if (!firstUserSample) firstUserSample = extractTextFromGenericContent(m.content).slice(0, 2000)
        }
        const formatTurnText = (rawStr, partIdx = 0) => {
          if (isUser) {
            const isLeadingPartInTurn =
              msgIdx < wireBoundary.firstModelIdx &&
              msgIdx === wireBoundary.boundary.turnIdx &&
              wireBoundary.boundary.partIdx !== null &&
              partIdx < wireBoundary.boundary.partIdx
            const isAnchoredPartInTurn =
              msgIdx < wireBoundary.firstModelIdx &&
              msgIdx === wireBoundary.boundary.turnIdx &&
              (wireBoundary.boundary.partIdx === null || partIdx === wireBoundary.boundary.partIdx)
            return cleanTurnUserString(rawStr, {
              isFirstUserNoSystem,
              mode,
              preset,
              appliedRules: activeRules,
              scopesTouched: activeScopes,
              escapeSlashes,
              codemodeBudgetRef: promptCodemodeBudgetRef,
              skipContentsSystemWaf: agyCliAutoStripped,
              isLeadingSystemScope: isPrecedingUserTurn || isLeadingPartInTurn,
              isPrecedingUserTurn,
              isAnchoredScope: isAnchoredPartInTurn,
              wafConfig,
              customRules: promptCustomRules,
              tagSpec: systemPromptTagSpec,
            })
          }
          if (isAssistant) {
            return cleanTurnModelString(rawStr, {
              mode,
              appliedRules: activeRules,
              scopesTouched: activeScopes,
              codemodeBudgetRef: promptCodemodeBudgetRef,
              wafConfig,
              customRules: promptCustomRules,
            })
          }
          const ctrlCleaned = stripIllegalControlChars(rawStr)
          return isTool ? cleanWireToolOutputText(ctrlCleaned) : ctrlCleaned
        }

        let nextMsg = m
        if (isAssistant && typeof nextMsg.reasoning_content === 'string') {
          const cleanRc = stripIllegalControlChars(nextMsg.reasoning_content)
          if (cleanRc !== nextMsg.reasoning_content) nextMsg = { ...nextMsg, reasoning_content: cleanRc }
        }
        if (isAssistant && typeof nextMsg.refusal === 'string') {
          const cleanRef = stripIllegalControlChars(collapseWireDataUrlsInText(nextMsg.refusal))
          if (cleanRef !== nextMsg.refusal) nextMsg = { ...nextMsg, refusal: cleanRef }
        }

        if (typeof nextMsg.content === 'string') {
          if (isUser) {
            const extracted = extractWireUserDataUrls(nextMsg.content)
            const nextText = formatTurnText(extracted.text, 0)
            if (extracted.media.length > 0) {
              turnBrokeCache = true
              nextMsg = {
                ...nextMsg,
                content: [
                  { type: 'text', text: nextText },
                  ...extracted.media.map((media) => buildWireImageBlock(protocol, media)),
                ],
              }
            } else if (nextText !== nextMsg.content) {
              nextMsg = { ...nextMsg, content: nextText }
            }
          } else {
            const nextText = formatTurnText(collapseWireDataUrlsInText(nextMsg.content), 0)
            if (isTool && !nextText.trim()) {
              const fallback =
                nextMsg.is_error === true || nextMsg.isError === true
                  ? 'Tool execution failed with no output.'
                  : 'Command executed successfully.'
              nextMsg = { ...nextMsg, content: fallback }
            } else if (nextText !== nextMsg.content) {
              nextMsg = { ...nextMsg, content: nextText }
            }
          }
        } else if (Array.isArray(nextMsg.content)) {
          let cChanged = false
          let nextContent = []
          for (let partIdx = 0; partIdx < nextMsg.content.length; partIdx += 1) {
            const part = nextMsg.content[partIdx]
            if (typeof part === 'string') {
              if (isUser) {
                const extracted = extractWireUserDataUrls(part)
                const nextText = formatTurnText(extracted.text, partIdx)
                if (extracted.media.length > 0) {
                  turnBrokeCache = true
                  cChanged = true
                  nextContent.push({ type: 'text', text: nextText })
                  for (const media of extracted.media) nextContent.push(buildWireImageBlock(protocol, media))
                  continue
                }
                if (nextText !== part) {
                  cChanged = true
                  nextContent.push(nextText)
                  continue
                }
              } else {
                const nextText = formatTurnText(collapseWireDataUrlsInText(part), partIdx)
                if (nextText !== part) {
                  cChanged = true
                  nextContent.push(nextText)
                  continue
                }
              }
              nextContent.push(part)
              continue
            }
            if (isPlainObj(part) && part.type === 'file' && isPlainObj(part.file)) {
              const decoded = decodeInlineTextDataUri(
                part.file.file_data || part.file.data,
                part.file.media_type || part.file.mime_type,
                part.file.filename,
                { extraDecodableTextMimes },
              )
              if (decoded !== null) {
                cChanged = true
                if (isUser) {
                  const extracted = extractWireUserDataUrls(decoded || '.')
                  if (extracted.media.length > 0) turnBrokeCache = true
                  nextContent.push({ type: 'text', text: formatTurnText(extracted.text, partIdx) })
                  for (const media of extracted.media) nextContent.push(buildWireImageBlock(protocol, media))
                } else {
                  nextContent.push({
                    type: 'text',
                    text: formatTurnText(collapseWireDataUrlsInText(decoded || '.'), partIdx),
                  })
                }
                continue
              }
            }
            if (
              isPlainObj(part) &&
              (part.type === 'image_url' || part.type === 'input_image' || part.type === 'output_image')
            ) {
              const normPart = normalizeOpenAIWireImagePart(part)
              if (normPart !== part) cChanged = true
              nextContent.push(normPart)
              continue
            }
            if (isPlainObj(part) && typeof part.text === 'string') {
              if (isUser) {
                const extracted = extractWireUserDataUrls(part.text)
                const nextText = formatTurnText(extracted.text, partIdx)
                if (nextText !== part.text || extracted.media.length > 0) {
                  if (extracted.media.length > 0) turnBrokeCache = true
                  cChanged = true
                  nextContent.push(nextText === part.text ? part : { ...part, text: nextText })
                  for (const media of extracted.media) nextContent.push(buildWireImageBlock(protocol, media))
                  continue
                }
              } else {
                const nextText = formatTurnText(collapseWireDataUrlsInText(part.text), partIdx)
                if (nextText !== part.text) {
                  cChanged = true
                  nextContent.push({ ...part, text: nextText })
                  continue
                }
              }
            }
            nextContent.push(part)
          }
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
                (p) =>
                  !(isPlainObj(p) && (p.type === 'text' || p.type === 'input_text') && !String(p.text || '').trim()),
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
            if (autoId) turnBrokeCache = true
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
            if (match.rewroteCall) turnBrokeCache = true
            if (
              !match.matched.legacy &&
              role === 'tool' &&
              match.canonicalId &&
              match.canonicalId !== nextMsg.tool_call_id
            ) {
              nextMsg = { ...nextMsg, tool_call_id: match.canonicalId }
            }
          } else {
            turnBrokeCache = true
            if (hasLaterNonToolTurn[msgIdx]) {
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
                      (p.type === 'image_url' ||
                        p.type === 'input_image' ||
                        p.type === 'input_audio' ||
                        p.type === 'file'),
                  )
                : []
              nextMsg = mediaParts.length
                ? { role: 'user', content: [{ type: 'text', text: note }, ...mediaParts] }
                : { role: 'user', content: note }
            }
          }
        }
        return nextMsg
      })
      cleanedTurns[msgIdx] = turnRun.result
      if (canCacheTurns) {
        if (turnBrokeCache) {
          preparedWire.commitBuilder.stopTurns()
        } else {
          const rec = buildSegmentRecord({
            rawDigest: turnDigests[msgIdx],
            rawValue: m,
            sanitizedValue: turnRun.result,
            changed: turnRun.result !== m,
            stateIn: turnStateIn,
            stateAfter: { codemodeRemaining: promptCodemodeBudgetRef.remaining },
            rulesApplied: turnRun.segRules,
            scopesTouched: turnRun.segScopes,
            maxEntryBytes: preparedWire.commitBuilder.maxEntryBytes,
          })
          preparedWire.commitBuilder.addTurn(rec)
        }
      }
    }
    preparedWire?.commitBuilder.recordTurnMetrics(wireTurnsReused, wireTurnsScanned)

    out.messages = finalStaticSystemText
      ? [{ role: 'system', content: finalStaticSystemText }, ...cleanedTurns]
      : cleanedTurns
  } else if (protocol === 'openai-responses') {
    const rawInstructionsTrim = typeof out.instructions === 'string' ? out.instructions.trim() : ''
    const staticParts = []
    if (rawInstructionsTrim) {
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

    const joinedRespStatic = staticParts.join('\n\n')
    finalStaticSystemText = runWireTextSystemSegment(joinedRespStatic, rawInstructionsTrim, leadIdx > 0)
    if (finalStaticSystemText) out.instructions = finalStaticSystemText
    else delete out.instructions

    if (typeof slicedInput === 'string') {
      wireTurnsScanned = 1
      preparedWire?.commitBuilder.recordTurnMetrics(0, 1)
      firstUserSample = slicedInput.slice(0, 2000)
      const extracted = extractWireUserDataUrls(slicedInput)
      const cleanedInput = cleanTurnUserString(extracted.text, {
        isFirstUserNoSystem: !hadInboundSystem,
        mode,
        preset,
        appliedRules,
        scopesTouched,
        escapeSlashes,
        codemodeBudgetRef: promptCodemodeBudgetRef,
        skipContentsSystemWaf: agyCliAutoStripped,
        wafConfig,
        customRules: promptCustomRules,
        tagSpec: systemPromptTagSpec,
      })
      if (extracted.media.length > 0) {
        out.input = [
          {
            type: 'message',
            role: 'user',
            content: [
              { type: 'input_text', text: cleanedInput },
              ...extracted.media.map((media) => buildWireImageBlock(protocol, media)),
            ],
          },
        ]
      } else {
        out.input = cleanedInput
      }
    } else if (Array.isArray(slicedInput)) {
      const foldedItems = []
      const foldedReminderBlocks = new WeakSet()
      const buildRespReminderBlocks = (reminders) =>
        reminders.map((r) => {
          const block = { type: 'input_text', text: r }
          foldedReminderBlocks.add(block)
          return block
        })
      let pendingReminders = []
      const mergeRespReminder = (item, reminders, prepend) => {
        const remBlocks = buildRespReminderBlocks(reminders)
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
          if (inboundSystemMode === 'strict_pure' || agyCliAutoStripped) {
            scopesTouched.add('system')
            appliedRules.add(agyCliAutoStripped ? 'inbound_system_agy_cli_strip' : 'inbound_system_strict_pure')
            continue
          }
          const wrapped = wrapMidTurnSystemReminder(extractTextFromGenericContent(it.content), {
            mode,
            appliedRules,
            scopesTouched,
            codemodeBudgetRef: promptCodemodeBudgetRef,
            wafConfig,
            customRules: promptCustomRules,
            dataUrlMode: effectiveDataUrlMode,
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
              content: buildRespReminderBlocks(pendingReminders),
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
            content: buildRespReminderBlocks(pendingReminders),
          })
        }
        pendingReminders = []
      }

      const hasLaterNonOutput = new Array(foldedItems.length).fill(false)
      let seenNonOutputFromRight = false
      let hasConfigUpdateItem = false
      for (let i = foldedItems.length - 1; i >= 0; i -= 1) {
        hasLaterNonOutput[i] = seenNonOutputFromRight
        const t = foldedItems[i]?.type
        if (t === 'configuration_update') hasConfigUpdateItem = true
        if (t !== 'configuration_update' && !isRespOutputType(t)) seenNonOutputFromRight = true
      }

      const tracker = createWireToolCallTracker()
      const mappedItems = new Array(foldedItems.length)
      const wireBoundary = resolveWireLeadingInjectionBoundary('openai-responses', foldedItems, {
        isRespCallType,
        extraDecodableTextMimes,
        foldedReminderBlocks,
      })
      const canCacheTurns =
        Boolean(preparedWire) &&
        !agyCliAutoStripped &&
        midTurnRemindersFolded === 0 &&
        !hasConfigUpdateItem &&
        wireBoundary.firstModelIdx < foldedItems.length
      const turnDigests = canCacheTurns ? foldedItems.map((it) => computeSegmentDigest(it)) : []
      const turnMatch = canCacheTurns
        ? preparedWire.resolveTurnPrefix({ codemodeRemaining: promptCodemodeBudgetRef.remaining }, turnDigests)
        : { matchedTurnCount: 0, matchedTurns: [] }
      let effectiveMatched = turnMatch.matchedTurnCount
      if (effectiveMatched > 0 && effectiveMatched < wireBoundary.firstModelIdx) effectiveMatched = 0
      wireTurnsReused = effectiveMatched
      wireTurnsScanned = foldedItems.length - effectiveMatched

      const inCallBatchRef = { value: false }
      let seenFirstUser = false
      for (let itemIdx = 0; itemIdx < effectiveMatched; itemIdx += 1) {
        const rec = turnMatch.matchedTurns[itemIdx]
        const rawIt = foldedItems[itemIdx]
        const outItem = materializeCachedSegment(rec, rawIt)
        mappedItems[itemIdx] = outItem
        if (rawIt?.type === 'input_text' && typeof rawIt.text === 'string') {
          seenFirstUser = true
          if (!firstUserSample) firstUserSample = rawIt.text.slice(0, 2000)
        } else if (rawIt?.type === 'input_file' && outItem?.role === 'user') {
          seenFirstUser = true
          if (!firstUserSample) firstUserSample = extractTextFromGenericContent(outItem.content).slice(0, 2000)
        } else {
          const rLower = typeof rawIt?.role === 'string' ? rawIt.role.toLowerCase() : ''
          const isU =
            rLower === 'user' ||
            (!rLower && !rawIt?.type && (typeof rawIt?.content === 'string' || Array.isArray(rawIt?.content)))
          if (isU) {
            seenFirstUser = true
            if (!firstUserSample) firstUserSample = extractTextFromGenericContent(rawIt.content).slice(0, 2000)
          }
        }
        replayWireTurnIntoTracker('openai-responses', outItem, foldedItems, itemIdx, tracker, {
          isRespCallType,
          isRespOutputType,
          inCallBatchRef,
        })
        promptCodemodeBudgetRef.remaining = rec.stateAfter?.codemodeRemaining ?? promptCodemodeBudgetRef.remaining
        mergeRuleIds(appliedRules, rec.rulesApplied)
        for (const s of rec.scopesTouched || []) scopesTouched.add(s)
        preparedWire.commitBuilder.addTurn(rec)
      }

      let inCallBatch = inCallBatchRef.value
      for (let itemIdx = effectiveMatched; itemIdx < foldedItems.length; itemIdx += 1) {
        const it = foldedItems[itemIdx]
        if (!isPlainObj(it)) {
          mappedItems[itemIdx] = it
          if (canCacheTurns) preparedWire.commitBuilder.stopTurns()
          continue
        }
        const turnStateIn = { codemodeRemaining: promptCodemodeBudgetRef.remaining }
        let turnBrokeCache = false
        const turnRun = withSegmentTelemetry(() => {
          if (it.type === 'input_text' && typeof it.text === 'string') {
            inCallBatch = false
            const isFirstUserNoSystem = !seenFirstUser && !hadInboundSystem
            const isPrecedingUserTurn = itemIdx < wireBoundary.firstModelIdx && itemIdx < wireBoundary.boundary.turnIdx
            const isAnchoredItem = itemIdx < wireBoundary.firstModelIdx && itemIdx === wireBoundary.boundary.turnIdx
            seenFirstUser = true
            if (!firstUserSample) firstUserSample = it.text.slice(0, 2000)
            const extracted = extractWireUserDataUrls(it.text)
            const cleanedTop = cleanTurnUserString(extracted.text, {
              isFirstUserNoSystem,
              mode,
              preset,
              appliedRules: activeRules,
              scopesTouched: activeScopes,
              escapeSlashes,
              codemodeBudgetRef: promptCodemodeBudgetRef,
              skipContentsSystemWaf: agyCliAutoStripped,
              isLeadingSystemScope: isPrecedingUserTurn,
              isPrecedingUserTurn,
              isAnchoredScope: isAnchoredItem,
              wafConfig,
              customRules: promptCustomRules,
              tagSpec: systemPromptTagSpec,
            })
            if (extracted.media.length > 0) {
              turnBrokeCache = true
              return {
                type: 'message',
                role: 'user',
                content: [
                  { type: 'input_text', text: cleanedTop },
                  ...extracted.media.map((media) => buildWireImageBlock(protocol, media)),
                ],
              }
            }
            return cleanedTop === it.text ? it : { ...it, text: cleanedTop }
          }
          if (it.type === 'input_image') {
            inCallBatch = false
            seenFirstUser = true
            const normImg = normalizeOpenAIWireImagePart(it)
            return {
              type: 'message',
              role: 'user',
              content: [normImg, { type: 'input_text', text: '.' }],
            }
          }
          if (it.type === 'input_file') {
            inCallBatch = false
            const isFirstUserNoSystem = !seenFirstUser && !hadInboundSystem
            const isPrecedingUserTurn = itemIdx < wireBoundary.firstModelIdx && itemIdx < wireBoundary.boundary.turnIdx
            const decodedTop = decodeInlineTextDataUri(
              it.file_data || it.file_url,
              it.media_type || it.mime_type,
              it.filename,
            )
            if (decodedTop !== null) {
              seenFirstUser = true
              const isAnchoredFile = itemIdx < wireBoundary.firstModelIdx && itemIdx === wireBoundary.boundary.turnIdx
              const extracted = extractWireUserDataUrls(decodedTop || '.')
              if (extracted.media.length > 0) turnBrokeCache = true
              const cleanedTop = cleanTurnUserString(extracted.text, {
                isFirstUserNoSystem,
                mode,
                preset,
                appliedRules: activeRules,
                scopesTouched: activeScopes,
                escapeSlashes,
                codemodeBudgetRef: promptCodemodeBudgetRef,
                skipContentsSystemWaf: agyCliAutoStripped,
                isLeadingSystemScope: isPrecedingUserTurn,
                isPrecedingUserTurn,
                isAnchoredScope: isAnchoredFile,
                wafConfig,
                customRules: promptCustomRules,
                tagSpec: systemPromptTagSpec,
              })
              if (!firstUserSample) firstUserSample = cleanedTop.slice(0, 2000)
              return {
                type: 'message',
                role: 'user',
                content: [
                  { type: 'input_text', text: cleanedTop },
                  ...extracted.media.map((media) => buildWireImageBlock(protocol, media)),
                ],
              }
            }
          }
          const role = typeof it.role === 'string' ? it.role.toLowerCase() : ''
          const isUser =
            role === 'user' || (!role && !it.type && (typeof it.content === 'string' || Array.isArray(it.content)))
          const isFirstUserNoSystem = isUser && !seenFirstUser && !hadInboundSystem
          const isPrecedingUserTurn =
            isUser && itemIdx < wireBoundary.firstModelIdx && itemIdx < wireBoundary.boundary.turnIdx
          if (isUser) {
            seenFirstUser = true
            if (!firstUserSample) firstUserSample = extractTextFromGenericContent(it.content).slice(0, 2000)
          }
          const isAssistant = role === 'assistant'
          const formatTurnText = (rawStr, partIdx = 0) => {
            if (isUser) {
              const isLeadingPartInTurn =
                itemIdx < wireBoundary.firstModelIdx &&
                itemIdx === wireBoundary.boundary.turnIdx &&
                wireBoundary.boundary.partIdx !== null &&
                partIdx < wireBoundary.boundary.partIdx
              const isAnchoredPartInTurn =
                itemIdx < wireBoundary.firstModelIdx &&
                itemIdx === wireBoundary.boundary.turnIdx &&
                (wireBoundary.boundary.partIdx === null || partIdx === wireBoundary.boundary.partIdx)
              return cleanTurnUserString(rawStr, {
                isFirstUserNoSystem,
                mode,
                preset,
                appliedRules: activeRules,
                scopesTouched: activeScopes,
                escapeSlashes,
                codemodeBudgetRef: promptCodemodeBudgetRef,
                skipContentsSystemWaf: agyCliAutoStripped,
                isLeadingSystemScope: isPrecedingUserTurn || isLeadingPartInTurn,
                isPrecedingUserTurn,
                isAnchoredScope: isAnchoredPartInTurn,
                wafConfig,
                customRules: promptCustomRules,
                tagSpec: systemPromptTagSpec,
              })
            }
            return isAssistant
              ? cleanTurnModelString(rawStr, {
                  mode,
                  appliedRules: activeRules,
                  scopesTouched: activeScopes,
                  codemodeBudgetRef: promptCodemodeBudgetRef,
                  wafConfig,
                  customRules: promptCustomRules,
                })
              : stripIllegalControlChars(rawStr)
          }

          let nextItem = it
          if (typeof nextItem.content === 'string') {
            if (isUser) {
              const extracted = extractWireUserDataUrls(nextItem.content)
              const nextText = formatTurnText(extracted.text, 0)
              if (extracted.media.length > 0) {
                turnBrokeCache = true
                nextItem = {
                  ...nextItem,
                  content: [
                    { type: 'input_text', text: nextText },
                    ...extracted.media.map((media) => buildWireImageBlock(protocol, media)),
                  ],
                }
              } else if (nextText !== nextItem.content) {
                nextItem = { ...nextItem, content: nextText }
              }
            } else {
              const nextText = formatTurnText(collapseWireDataUrlsInText(nextItem.content), 0)
              if (nextText !== nextItem.content) nextItem = { ...nextItem, content: nextText }
            }
          } else if (Array.isArray(nextItem.content)) {
            let cChanged = false
            let nextContent = []
            for (let partIdx = 0; partIdx < nextItem.content.length; partIdx += 1) {
              const part = nextItem.content[partIdx]
              if (typeof part === 'string') {
                if (isUser) {
                  const extracted = extractWireUserDataUrls(part)
                  const nextText = formatTurnText(extracted.text, partIdx)
                  if (extracted.media.length > 0) {
                    turnBrokeCache = true
                    cChanged = true
                    nextContent.push({ type: 'input_text', text: nextText })
                    for (const media of extracted.media) nextContent.push(buildWireImageBlock(protocol, media))
                    continue
                  }
                  if (nextText !== part) {
                    cChanged = true
                    nextContent.push(nextText)
                    continue
                  }
                } else {
                  const nextText = formatTurnText(collapseWireDataUrlsInText(part), partIdx)
                  if (nextText !== part) {
                    cChanged = true
                    nextContent.push(nextText)
                    continue
                  }
                }
                nextContent.push(part)
                continue
              }
              if (isPlainObj(part) && part.type === 'input_file') {
                const decoded = decodeInlineTextDataUri(
                  part.file_data || part.file_url,
                  part.media_type || part.mime_type,
                  part.filename,
                  { extraDecodableTextMimes },
                )
                if (decoded !== null) {
                  cChanged = true
                  if (isUser) {
                    const extracted = extractWireUserDataUrls(decoded || '.')
                    if (extracted.media.length > 0) turnBrokeCache = true
                    nextContent.push({ type: 'input_text', text: formatTurnText(extracted.text, partIdx) })
                    for (const media of extracted.media) nextContent.push(buildWireImageBlock(protocol, media))
                  } else {
                    nextContent.push({
                      type: 'input_text',
                      text: formatTurnText(collapseWireDataUrlsInText(decoded || '.'), partIdx),
                    })
                  }
                  continue
                }
              }
              if (
                isPlainObj(part) &&
                (part.type === 'image_url' || part.type === 'input_image' || part.type === 'output_image')
              ) {
                const normPart = normalizeOpenAIWireImagePart(part)
                if (normPart !== part) cChanged = true
                nextContent.push(normPart)
                continue
              }
              if (isPlainObj(part) && typeof part.text === 'string') {
                if (isUser) {
                  const extracted = extractWireUserDataUrls(part.text)
                  const nextText = formatTurnText(extracted.text, partIdx)
                  if (nextText !== part.text || extracted.media.length > 0) {
                    if (extracted.media.length > 0) turnBrokeCache = true
                    cChanged = true
                    nextContent.push(nextText === part.text ? part : { ...part, text: nextText })
                    for (const media of extracted.media) nextContent.push(buildWireImageBlock(protocol, media))
                    continue
                  }
                } else {
                  const nextText = formatTurnText(collapseWireDataUrlsInText(part.text), partIdx)
                  if (nextText !== part.text) {
                    cChanged = true
                    nextContent.push({ ...part, text: nextText })
                    continue
                  }
                }
              }
              nextContent.push(part)
            }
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
            if (autoId) turnBrokeCache = true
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
            tracker.registerCall({
              id: rawCallId,
              name: builtinName,
              autoId,
              adoptId(adopted) {
                const host = mappedItems[hostIdx]
                if (isPlainObj(host)) mappedItems[hostIdx] = { ...host, call_id: adopted }
              },
            })
            return nextItem
          }

          if (isRespOutputType(nextItem.type)) {
            inCallBatch = false
            let extractedOutText = ''
            const preservedMediaParts = []
            if (typeof nextItem.output === 'string') {
              const cleanOut = cleanWireToolOutputText(
                stripIllegalControlChars(collapseWireDataUrlsInText(nextItem.output)),
              )
              extractedOutText = cleanOut
              const finalOut = cleanOut.trim() ? cleanOut : 'Command executed successfully.'
              if (finalOut !== nextItem.output) nextItem = { ...nextItem, output: finalOut }
            } else if (Array.isArray(nextItem.output)) {
              let outArrChanged = false
              const textPieces = []
              const nextOutArr = []
              for (const sub of nextItem.output) {
                if (typeof sub === 'string') {
                  const cleanStr = cleanWireToolOutputText(stripIllegalControlChars(collapseWireDataUrlsInText(sub)))
                  if (!cleanStr.trim() && sub.trim()) {
                    outArrChanged = true
                    continue
                  }
                  textPieces.push(cleanStr)
                  if (cleanStr !== sub) {
                    outArrChanged = true
                    nextOutArr.push(cleanStr)
                    continue
                  }
                  nextOutArr.push(sub)
                  continue
                }
                if (isPlainObj(sub) && sub.type === 'input_file') {
                  const dec = decodeInlineTextDataUri(
                    sub.file_data || sub.file_url,
                    sub.media_type || sub.mime_type,
                    sub.filename,
                  )
                  if (dec !== null) {
                    outArrChanged = true
                    const cleanDec =
                      cleanWireToolOutputText(stripIllegalControlChars(collapseWireDataUrlsInText(dec))) || '.'
                    textPieces.push(cleanDec)
                    nextOutArr.push({ type: 'input_text', text: cleanDec })
                    continue
                  }
                  preservedMediaParts.push(sub)
                } else if (isPlainObj(sub) && (sub.type === 'input_image' || sub.type === 'image_url')) {
                  const normSub = normalizeOpenAIWireImagePart(sub)
                  if (normSub !== sub) outArrChanged = true
                  preservedMediaParts.push(normSub)
                  nextOutArr.push(normSub)
                  continue
                } else if (isPlainObj(sub) && typeof sub.text === 'string') {
                  const cleanSub = cleanWireToolOutputText(
                    stripIllegalControlChars(collapseWireDataUrlsInText(sub.text)),
                  )
                  if (!cleanSub.trim() && sub.text.trim()) {
                    outArrChanged = true
                    continue
                  }
                  textPieces.push(cleanSub)
                  if (cleanSub !== sub.text) {
                    outArrChanged = true
                    nextOutArr.push({ ...sub, text: cleanSub })
                    continue
                  }
                }
                nextOutArr.push(sub)
              }
              extractedOutText = textPieces.join('\n')
              if (
                !extractedOutText.trim() &&
                preservedMediaParts.length === 0 &&
                nextOutArr.length === 0 &&
                outArrChanged
              ) {
                extractedOutText = 'Command executed successfully.'
                nextOutArr.push({ type: 'input_text', text: extractedOutText })
              }
              if (outArrChanged) nextItem = { ...nextItem, output: nextOutArr }
            } else if (isPlainObj(nextItem.output)) {
              const isNativeMediaOut =
                nextItem.output.type === 'input_image' ||
                nextItem.output.type === 'image_url' ||
                nextItem.output.type === 'input_file'
              const foldedObj = isNativeMediaOut
                ? normalizeOpenAIWireImagePart(nextItem.output)
                : cleanWireToolOutputObj(collapseWireDataUrlsInValue(nextItem.output))
              if (isNativeMediaOut) preservedMediaParts.push(foldedObj)
              const cleanObj = sanitizeJsonControlCharsDeep(foldedObj)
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
              if (match.rewroteCall) turnBrokeCache = true
              if (match.canonicalId && match.canonicalId !== nextItem.call_id) {
                nextItem = { ...nextItem, call_id: match.canonicalId }
              }
              return nextItem
            }
            turnBrokeCache = true
            if (hasLaterNonOutput[itemIdx]) {
              const note = formatHistoricalOrphanToolNote(fallbackOutName || rawOutId, extractedOutText, false)
              return {
                type: 'message',
                role: 'user',
                content: [{ type: 'input_text', text: note }, ...preservedMediaParts],
              }
            }
            return nextItem
          }

          if (nextItem.type !== 'reasoning') inCallBatch = false
          return nextItem
        })
        mappedItems[itemIdx] = turnRun.result
        if (canCacheTurns) {
          if (turnBrokeCache) {
            preparedWire.commitBuilder.stopTurns()
          } else {
            const rec = buildSegmentRecord({
              rawDigest: turnDigests[itemIdx],
              rawValue: it,
              sanitizedValue: turnRun.result,
              changed: turnRun.result !== it,
              stateIn: turnStateIn,
              stateAfter: { codemodeRemaining: promptCodemodeBudgetRef.remaining },
              rulesApplied: turnRun.segRules,
              scopesTouched: turnRun.segScopes,
              maxEntryBytes: preparedWire.commitBuilder.maxEntryBytes,
            })
            preparedWire.commitBuilder.addTurn(rec)
          }
        }
      }
      preparedWire?.commitBuilder.recordTurnMetrics(wireTurnsReused, wireTurnsScanned)
      out.input = mappedItems
    }
  } else if (protocol === 'gemini') {
    if (Object.hasOwn(out, 'system_instruction')) {
      if (out.systemInstruction === undefined) {
        out.systemInstruction = out.system_instruction
      } else {
        strippedFields.add('system_instruction')
        scopesTouched.add('system')
      }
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

    const joinedGeminiStatic = staticParts.join('\n\n')
    let runningGeminiWafCodemode = PI_CODEMODE_SCAN_MAX_CHARS
    if (preparedWire?.systemHit && wireSystemDigest) {
      wireSysHit = true
      const hit = preparedWire.systemHit
      finalStaticSystemText = hit.mode === 'passthrough' ? topSys : (hit.sanitized?.text ?? '')
      hadInboundSystem =
        Boolean(hit.stateAfter?.hadInboundSystem ?? Boolean(joinedGeminiStatic.trim())) || hasLeadingAttachedInTurn1
      cleanedCallerSystem =
        hit.stateAfter?.callerText !== undefined
          ? hit.stateAfter.callerText
          : hit.mode === 'passthrough'
            ? joinedGeminiStatic.trim()
            : ''
      cleanedGlobalPrompt = hit.stateAfter?.globalText ?? ''
      runningGeminiWafCodemode = hit.stateAfter?.codemodeRemaining ?? runningGeminiWafCodemode
      if (finalStaticSystemText) {
        out.systemInstruction =
          hit.mode === 'override' && hit.sanitized?.systemInstruction !== undefined
            ? hit.sanitized.systemInstruction
            : out.systemInstruction
      } else {
        delete out.systemInstruction
      }
      mergeRuleIds(appliedRules, hit.rulesApplied)
      for (const s of hit.scopesTouched || []) scopesTouched.add(s)
      preparedWire.commitBuilder.setSystem(hit)
    } else {
      const sysRun = withSegmentTelemetry((segRules, segScopes) => {
        const runGemSysWaf = (text, deconflictTags) => {
          const cleanPending = text ? stripIllegalControlChars(text).trim() : ''
          if (cleanPending !== (text || '').trim()) segRules.add('transport_control_chars')
          if (!cleanPending) return ''
          const wafSys = runCragWafSanitizeGeminiBody(
            { systemInstruction: { parts: [{ text: cleanPending }] } },
            {
              mode,
              preset,
              deconflictHostTags: deconflictTags,
              hasSystemInstruction: true,
              skipContentsSystemWaf: agyCliAutoStripped,
              sanitizeToolsDescription: false,
              cleanUndefined: false,
              initialCodemodeBudget: runningGeminiWafCodemode,
              appliedRules: segRules,
              scopesTouched: segScopes,
              wafConfig,
              tagSpec: systemPromptTagSpec,
            },
          )
          runningGeminiWafCodemode = wafSys.finalCodemodeRemaining ?? runningGeminiWafCodemode
          return extractSystemText(wafSys.body.systemInstruction)
        }
        const res = resolveClassifiedSystem(joinedGeminiStatic, runGemSysWaf)
        const resolvedSysText = res.topLevelMerged
        const resolvedSysInst = resolvedSysText ? { parts: [{ text: resolvedSysText }] } : undefined
        if (resolvedSysText !== topSys || leadIdx > 0) segScopes.add('system')
        return {
          resolvedSysInst,
          resolvedSysText,
          callerText: res.callerText,
          globalText: res.globalText,
        }
      })
      finalStaticSystemText = sysRun.result.resolvedSysText
      cleanedCallerSystem = sysRun.result.callerText
      cleanedGlobalPrompt = sysRun.result.globalText
      if (finalStaticSystemText) out.systemInstruction = sysRun.result.resolvedSysInst
      else delete out.systemInstruction
      if (preparedWire && wireSystemDigest) {
        const sysRec = buildSegmentRecord({
          rawDigest: wireSystemDigest,
          rawValue: rawWireSystemInput,
          sanitizedValue: {
            text: finalStaticSystemText,
            systemInstruction: finalStaticSystemText ? out.systemInstruction : null,
          },
          changed: true,
          stateIn: { codemodeRemaining: PI_CODEMODE_SCAN_MAX_CHARS },
          stateAfter: {
            codemodeRemaining: runningGeminiWafCodemode,
            hadInboundSystem: hadInboundSystem ? 1 : 0,
            callerText: cleanedCallerSystem,
            globalText: cleanedGlobalPrompt,
          },
          rulesApplied: sysRun.segRules,
          scopesTouched: sysRun.segScopes,
          maxEntryBytes: preparedWire.commitBuilder.maxEntryBytes,
        })
        preparedWire.commitBuilder.setSystem(sysRec)
      }
    }

    const stripInboundSystem = inboundSystemMode === 'strict_pure' || agyCliAutoStripped
    const slicedContents = rawContents.slice(leadIdx)
    const foldedContents = []
    let pendingReminders = []
    const zeroCodemodeBudget = { remaining: 0 }
    for (let i = 0; i < slicedContents.length; i += 1) {
      const c = slicedContents[i]
      if (!isPlainObj(c)) {
        foldedContents.push(c)
        continue
      }
      const role = typeof c.role === 'string' ? c.role.toLowerCase() : ''
      if (role === 'system' || role === 'developer') {
        if (stripInboundSystem) {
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
          scopesTouched,
          codemodeBudgetRef: zeroCodemodeBudget,
          wafConfig,
          customRules: [],
          dataUrlMode: effectiveDataUrlMode,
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

    const applyGeminiWireMediaDotGuard = (turnsArr) =>
      turnsArr.map((turn) => {
        if (!isPlainObj(turn) || !Array.isArray(turn.parts)) return turn
        const roleLower = typeof turn.role === 'string' ? turn.role.toLowerCase() : ''
        const isUser = roleLower !== 'model' && roleLower !== 'assistant'
        if (!isUser) return turn
        const hasMedia = turn.parts.some(
          (p) =>
            isPlainObj(p) &&
            (p.inlineData != null || p.inline_data != null || p.fileData != null || p.file_data != null),
        )
        const hasFr = turn.parts.some(
          (p) => isPlainObj(p) && (p.functionResponse != null || p.function_response != null),
        )
        const hasNonEmptyText = turn.parts.some(
          (p) => isPlainObj(p) && p.thought !== true && typeof p.text === 'string' && p.text.trim(),
        )
        if (hasMedia && !hasFr && !hasNonEmptyText) {
          const filtered = turn.parts.filter(
            (p) => !(isPlainObj(p) && p.thought !== true && typeof p.text === 'string' && !p.text.trim()),
          )
          filtered.push({ text: '.' })
          return { ...turn, parts: filtered }
        }
        return turn
      })

    const tracker = createWireToolCallTracker()
    const mappedContents = new Array(foldedContents.length)
    const firstModelIdx = findGeminiFirstModelIdx(foldedContents)
    const canCacheTurns =
      Boolean(preparedWire) &&
      !agyCliAutoStripped &&
      midTurnRemindersFolded === 0 &&
      firstModelIdx < foldedContents.length
    const turnDigests = canCacheTurns ? foldedContents.map((c) => computeSegmentDigest(c)) : []
    const turnMatch = canCacheTurns
      ? preparedWire.resolveTurnPrefix({ codemodeRemaining: runningGeminiWafCodemode }, turnDigests)
      : { matchedTurnCount: 0, matchedTurns: [] }
    let effectiveMatched = turnMatch.matchedTurnCount
    if (effectiveMatched > 0 && effectiveMatched < firstModelIdx) effectiveMatched = 0
    wireTurnsReused = effectiveMatched
    wireTurnsScanned = foldedContents.length - effectiveMatched
    const finalContents = []

    const mapSingleGeminiWireTurn = (turnIdx) => {
      const c = foldedContents[turnIdx]
      let brokeCache = false
      if (!isPlainObj(c) || !Array.isArray(c.parts)) {
        mappedContents[turnIdx] = c
        return { mapped: c, brokeCache: true }
      }
      const roleLower = typeof c.role === 'string' ? c.role.toLowerCase() : ''
      const isModel = roleLower === 'model' || roleLower === 'assistant'
      const isUser = !isModel
      const isHistoricalTurn = turnIdx < foldedContents.length - 1
      if (isModel) tracker.startNewAssistantBatch()
      if (isUser && !firstUserSample) {
        firstUserSample = c.parts
          .map((p) => (isPlainObj(p) && typeof p.text === 'string' ? p.text : ''))
          .filter(Boolean)
          .join('\n')
          .slice(0, 2000)
      }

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
              nextParts.push({ text: stripIllegalControlChars(dec.text || '.') })
              continue
            }
          }
          const normInline = normalizeGeminiWireInlinePart(p)
          if (normInline !== p) turnChanged = true
          nextParts.push(normInline)
          continue
        }
        if (typeof p.text === 'string') {
          if (hasSignedThoughtField(p)) {
            nextParts.push(p)
            continue
          }
          const nextText = stripIllegalControlChars(p.text)
          if (nextText !== p.text) {
            turnChanged = true
            activeRules.add('transport_control_chars')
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
          if (autoId) brokeCache = true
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
              const patchTurnFcId = (hostTurn) => {
                if (!hostTurn || !Array.isArray(hostTurn.parts)) return hostTurn
                const idxToPatch = isPlainObj(hostTurn.parts[slotIdx]?.functionCall)
                  ? slotIdx
                  : hostTurn.parts.findIndex(
                      (pt) =>
                        isPlainObj(pt?.functionCall) && pt.functionCall.name === rawFc.name && !pt.functionCall.id,
                    )
                if (idxToPatch < 0) return hostTurn
                const clonedParts = [...hostTurn.parts]
                clonedParts[idxToPatch] = {
                  ...clonedParts[idxToPatch],
                  functionCall: { ...clonedParts[idxToPatch].functionCall, id: adopted },
                }
                return { ...hostTurn, parts: clonedParts }
              }
              if (mappedContents[hostTurnIdx]) {
                mappedContents[hostTurnIdx] = patchTurnFcId(mappedContents[hostTurnIdx])
              }
              if (finalContents[hostTurnIdx]) {
                finalContents[hostTurnIdx] = patchTurnFcId(finalContents[hostTurnIdx])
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
            const ctrlResp = sanitizeJsonControlCharsDeep(nextFr.response)
            if (ctrlResp !== nextFr.response) activeRules.add('transport_control_chars')
            const cleanResp = isProtectedThoughtPart(p) ? ctrlResp : cleanWireToolOutputObj(ctrlResp)
            if (cleanResp !== nextFr.response) {
              nextFr = { ...nextFr, response: cleanResp }
              frChanged = true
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
                    const decClean = stripIllegalControlChars(dec.text)
                    return {
                      text: (isProtectedThoughtPart(p) ? decClean : cleanWireToolOutputText(decClean)) || '.',
                    }
                  }
                }
                const normNested = normalizeGeminiWireInlinePart(np)
                if (normNested !== np) nestedChanged = true
                preservedNestedMedia.push(normNested)
                return normNested
              } else if (isPlainObj(np.fileData) || isPlainObj(np.file_data)) {
                preservedNestedMedia.push(np)
              } else if (typeof np.text === 'string' && !isProtectedThoughtPart(np)) {
                const ctrlN = stripIllegalControlChars(np.text)
                if (ctrlN !== np.text) activeRules.add('transport_control_chars')
                const cleanN = isProtectedThoughtPart(p) ? ctrlN : cleanWireToolOutputText(ctrlN)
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
            if (match.rewroteCall) brokeCache = true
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
          brokeCache = true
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
      const mapped = turnChanged ? { ...c, parts: nextParts } : c
      mappedContents[turnIdx] = mapped
      return { mapped, brokeCache }
    }

    const hasGeminiSystem = hadInboundSystem
    const deconflictUserHostTags = mode !== 'off' && preset === 'official_full'
    let seenUserBeforeTail = false

    for (let ti = 0; ti < effectiveMatched; ti += 1) {
      const rec = turnMatch.matchedTurns[ti]
      const rawC = foldedContents[ti]
      const outTurn = materializeCachedSegment(rec, rawC)
      mappedContents[ti] = outTurn
      finalContents.push(outTurn)
      const rLower = typeof rawC?.role === 'string' ? rawC.role.toLowerCase() : ''
      if (rLower !== 'model' && rLower !== 'assistant') {
        seenUserBeforeTail = true
        if (!firstUserSample && Array.isArray(rawC?.parts)) {
          firstUserSample = rawC.parts
            .map((p) => (isPlainObj(p) && typeof p.text === 'string' ? p.text : ''))
            .filter(Boolean)
            .join('\n')
            .slice(0, 2000)
        }
      }
      replayWireTurnIntoTracker('gemini', outTurn, foldedContents, ti, tracker)
      runningGeminiWafCodemode = rec.stateAfter?.codemodeRemaining ?? runningGeminiWafCodemode
      mergeRuleIds(appliedRules, rec.rulesApplied)
      for (const s of rec.scopesTouched || []) scopesTouched.add(s)
      preparedWire.commitBuilder.addTurn(rec)
    }

    if (effectiveMatched === 0 && firstModelIdx > 0) {
      const leadStateIn = { codemodeRemaining: runningGeminiWafCodemode }
      let leadBroke = false
      const leadRun = withSegmentTelemetry((segRules, segScopes) => {
        const mappedLead = []
        for (let li = 0; li < firstModelIdx; li += 1) {
          const { mapped, brokeCache } = mapSingleGeminiWireTurn(li)
          if (brokeCache) leadBroke = true
          mappedLead.push(mapped)
        }
        const wafLead = runCragWafSanitizeGeminiBody(
          { contents: mappedLead },
          {
            mode,
            preset,
            deconflictHostTags: deconflictHostTagsFlag,
            hasSystemInstruction: hasGeminiSystem,
            skipContentsSystemWaf: agyCliAutoStripped,
            sanitizeToolsDescription: false,
            cleanUndefined: false,
            initialCodemodeBudget: runningGeminiWafCodemode,
            appliedRules: segRules,
            scopesTouched: segScopes,
            wafConfig,
            tagSpec: systemPromptTagSpec,
          },
        )
        runningGeminiWafCodemode = wafLead.finalCodemodeRemaining ?? runningGeminiWafCodemode
        const postLead = postProcessCragContents(wafLead.body.contents || [], {
          escapeSlashes,
          deconflictUserHostTags,
          appliedRules: segRules,
          scopesTouched: segScopes,
          tagSpec: systemPromptTagSpec,
        })
        return applyGeminiWireMediaDotGuard(postLead)
      })
      for (const t of leadRun.result) finalContents.push(t)
      for (let li = 0; li < firstModelIdx; li += 1) {
        const rLower = typeof foldedContents[li]?.role === 'string' ? foldedContents[li].role.toLowerCase() : ''
        if (rLower !== 'model' && rLower !== 'assistant') seenUserBeforeTail = true
      }
      if (canCacheTurns) {
        if (leadBroke || leadRun.result.length !== firstModelIdx) {
          preparedWire.commitBuilder.stopTurns()
        } else {
          for (let li = 0; li < firstModelIdx; li += 1) {
            const isLast = li === firstModelIdx - 1
            const rec = buildSegmentRecord({
              rawDigest: turnDigests[li],
              rawValue: foldedContents[li],
              sanitizedValue: leadRun.result[li],
              changed: leadRun.result[li] !== foldedContents[li],
              stateIn: leadStateIn,
              stateAfter: isLast ? { codemodeRemaining: runningGeminiWafCodemode } : leadStateIn,
              rulesApplied: isLast ? leadRun.segRules : [],
              scopesTouched: isLast ? leadRun.segScopes : [],
              maxEntryBytes: preparedWire.commitBuilder.maxEntryBytes,
            })
            preparedWire.commitBuilder.addTurn(rec)
          }
        }
      }
    }

    const geminiTailStart = effectiveMatched > 0 ? effectiveMatched : firstModelIdx
    for (let ti = geminiTailStart; ti < foldedContents.length; ti += 1) {
      const rawC = foldedContents[ti]
      const tStateIn = { codemodeRemaining: runningGeminiWafCodemode }
      let tBroke = false
      const tRun = withSegmentTelemetry((segRules, segScopes) => {
        const { mapped, brokeCache } = mapSingleGeminiWireTurn(ti)
        if (brokeCache) tBroke = true
        const wafT = runCragWafSanitizeGeminiBody(
          { contents: [mapped] },
          {
            mode,
            preset,
            deconflictHostTags: deconflictHostTagsFlag,
            hasSystemInstruction: hasGeminiSystem,
            skipContentsSystemWaf: agyCliAutoStripped,
            sanitizeToolsDescription: false,
            cleanUndefined: false,
            initialCodemodeBudget: runningGeminiWafCodemode,
            forceAllContentScope: true,
            seenFirstUserBeforeTail: seenUserBeforeTail,
            appliedRules: segRules,
            scopesTouched: segScopes,
            wafConfig,
            tagSpec: systemPromptTagSpec,
          },
        )
        runningGeminiWafCodemode = wafT.finalCodemodeRemaining ?? runningGeminiWafCodemode
        const postT = postProcessCragContents(wafT.body.contents || [], {
          escapeSlashes,
          deconflictUserHostTags,
          appliedRules: segRules,
          scopesTouched: segScopes,
          tagSpec: systemPromptTagSpec,
        })
        return applyGeminiWireMediaDotGuard(postT)
      })
      const rLower = typeof rawC?.role === 'string' ? rawC.role.toLowerCase() : ''
      if (rLower !== 'model' && rLower !== 'assistant') seenUserBeforeTail = true
      for (const pt of tRun.result) finalContents.push(pt)
      if (canCacheTurns) {
        if (tBroke || tRun.result.length !== 1) {
          preparedWire.commitBuilder.stopTurns()
        } else {
          const rec = buildSegmentRecord({
            rawDigest: turnDigests[ti],
            rawValue: rawC,
            sanitizedValue: tRun.result[0],
            changed: tRun.result[0] !== rawC,
            stateIn: tStateIn,
            stateAfter: { codemodeRemaining: runningGeminiWafCodemode },
            rulesApplied: tRun.segRules,
            scopesTouched: tRun.segScopes,
            maxEntryBytes: preparedWire.commitBuilder.maxEntryBytes,
          })
          preparedWire.commitBuilder.addTurn(rec)
        }
      }
    }
    preparedWire?.commitBuilder.recordTurnMetrics(wireTurnsReused, wireTurnsScanned)
    out.contents = finalContents
  }

  // 4b. Step 4 (Place): apply post-WAF system placement (system_prompt_append | contents)
  const hasRemainingAttachedInTurn1 = hasAttachedSystemBlockInTurn1(protocol, out, systemPromptTagSpec)
  const stripInboundAtPlace = inboundSystemMode === 'strict_pure' || agyCliAutoStripped
  const keepAppendUnchanged = systemPlacementRequested !== 'contents' && !stripInboundAtPlace
  const placementResult = applyPostWafSystemPlacement(protocol, out, {
    systemPlacementRequested,
    inboundSystemMode,
    agyCliAutoStripped,
    hadInboundSystem,
    hasLeadingAttachedSystem: hasRemainingAttachedInTurn1,
    cleanedCallerSystem,
    cleanedGlobalPrompt,
    preserveTopLevelUntouched: keepAppendUnchanged,
    effectiveIsCompact,
    maxAttachedPromptBytes,
    appliedRules,
    scopesTouched,
    tagSpec: systemPromptTagSpec,
  })
  finalStaticSystemText = extractTopLevelSystemForProtocol(protocol, out)

  // 5. Strip foreign top-level system keys unconditionally, then client session/internal control keys, cosmetic keys, and `observe_strip_7d` unknown keys
  for (const foreignSysKey of stripForeignTopLevelSystemKeys(out, protocol)) {
    strippedFields.add(foreignSysKey)
    scopesTouched.add('system')
  }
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

  // 6. Capability-gated `system_prompt_mode` (`0.5.7` requires it; `0.5.8+` `acp_admission_v1` forbids/deprecates it,
  //    while `acp_custom_agent_v1` re-enables `"zero"` + brand-neutral `custom_agent_profile`).
  if (!targetSupportsAcpAdmission || (isZeroPreset && supportsAcpCustomAgent)) {
    out.system_prompt_mode = preset
    if (isZeroPreset && supportsAcpCustomAgent) {
      out.custom_agent_profile = resolveCustomAgentProfileForPolicy(policy)
    }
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
    system_policy_mode: placementResult.systemPolicyMode,
    system_placement_requested: systemPlacementRequested,
    system_placement_effective: placementResult.systemPlacementEffective,
    waf_pipeline_order: 'classify_then_waf_then_place',
    ...(preparedWire
      ? {
          prefix_cache: {
            system_hit: wireSysHit,
            tools_hit: wireToolsHit,
            turns_reused: wireTurnsReused,
            turns_scanned: wireTurnsScanned,
          },
        }
      : {}),
  }

  const prefixCommit = preparedWire ? preparedWire.commitBuilder.build() : null
  return {
    body: out,
    report,
    calibration,
    toolSchemasByName,
    ...(prefixCommit ? { prefixCommit } : {}),
  }
}

const PREVIEW_MAX_PROMPT_CHARS = 131_072
const PREVIEW_MAX_TOOL_DESC_CHARS = 65_536
const PREVIEW_MAX_TOOL_NAME_CHARS = 128

function wafPreviewError(message) {
  const err = new TypeError(message)
  err.code = 'invalid_gemini_waf_sanitizer'
  return err
}

/**
 * Pure, read-only dry-run preview for the System Prompt -> Google WAF 429 panel.
 * Evaluates a draft (or currently saved) `gemini.waf_sanitizer` config against sample
 * prompt / user_message / tool_description inputs without mutating saved configuration.
 */
export function previewGeminiWafSanitizer(input = {}, savedRouting = {}) {
  if (!isPlainObj(input)) {
    throw wafPreviewError('预览请求体必须是 JSON 对象')
  }

  const rawChannel = input.channel === undefined ? 'craggemini' : input.channel
  if (rawChannel !== 'craggemini' && rawChannel !== 'google_direct') {
    throw wafPreviewError(`channel 必须是 craggemini 或 google_direct，收到 ${String(rawChannel)}`)
  }
  const channel = rawChannel

  let normalizationMode
  if (Object.hasOwn(input, 'normalization_mode') && input.normalization_mode !== undefined) {
    if (
      input.normalization_mode !== 'auto' &&
      input.normalization_mode !== 'strict' &&
      input.normalization_mode !== 'off'
    ) {
      throw wafPreviewError(`normalization_mode 必须是 auto / strict / off，收到 ${String(input.normalization_mode)}`)
    }
    normalizationMode = input.normalization_mode
  } else {
    normalizationMode = normalizePromptNormalizationMode(savedRouting?.compatibility?.craggemini_prompt_normalization)
  }

  const prompt = input.prompt === undefined ? '' : input.prompt
  if (typeof prompt !== 'string') throw wafPreviewError('prompt 必须是字符串')
  if (prompt.length > PREVIEW_MAX_PROMPT_CHARS) {
    throw wafPreviewError(`prompt 长度不能超过 ${PREVIEW_MAX_PROMPT_CHARS} 字符`)
  }

  const userMessage = input.user_message === undefined ? '' : input.user_message
  if (typeof userMessage !== 'string') throw wafPreviewError('user_message 必须是字符串')
  if (userMessage.length > PREVIEW_MAX_PROMPT_CHARS) {
    throw wafPreviewError(`user_message 长度不能超过 ${PREVIEW_MAX_PROMPT_CHARS} 字符`)
  }

  const toolDescription = input.tool_description === undefined ? '' : input.tool_description
  if (typeof toolDescription !== 'string') throw wafPreviewError('tool_description 必须是字符串')
  if (toolDescription.length > PREVIEW_MAX_TOOL_DESC_CHARS) {
    throw wafPreviewError(`tool_description 长度不能超过 ${PREVIEW_MAX_TOOL_DESC_CHARS} 字符`)
  }

  const rawToolName = input.tool_name === undefined ? 'sample_tool' : input.tool_name
  if (typeof rawToolName !== 'string') throw wafPreviewError('tool_name 必须是字符串')
  if (rawToolName.length > PREVIEW_MAX_TOOL_NAME_CHARS) {
    throw wafPreviewError(`tool_name 长度不能超过 ${PREVIEW_MAX_TOOL_NAME_CHARS} 字符`)
  }
  const toolName = rawToolName.trim() || 'sample_tool'

  let effectiveConfig
  if (Object.hasOwn(input, 'config') && input.config !== undefined) {
    validateGeminiWafSanitizerPatch(input.config, 'config')
    effectiveConfig = mergeGeminiWafSanitizerConfig(savedRouting?.gemini?.waf_sanitizer, input.config)
  } else {
    effectiveConfig = normalizeGeminiWafSanitizerConfig(savedRouting?.gemini?.waf_sanitizer)
  }

  const hasPrompt = prompt.length > 0
  const hasUser = userMessage.length > 0
  const hasTool = toolDescription.length > 0
  const sentinelSchema = {
    type: 'object',
    properties: { query: { type: 'string' } },
    required: ['query'],
  }

  const reqBody = {
    model: 'gemini-2.5-pro',
    ...(hasPrompt ? { systemInstruction: { parts: [{ text: prompt }] } } : {}),
    ...(hasUser ? { contents: [{ role: 'user', parts: [{ text: userMessage }] }] } : {}),
    ...(hasTool
      ? {
          tools: [
            {
              functionDeclarations: [
                {
                  name: toolName,
                  description: toolDescription,
                  parameters: structuredClone(sentinelSchema),
                },
              ],
            },
          ],
        }
      : {}),
  }

  const customMatchTracker = createCustomMatchTracker()
  const res = normalizeGeminiOutboundPrompt(reqBody, {
    target: channel === 'google_direct' ? 'gemini' : 'antigravity',
    policy: {
      preset: 'zero',
      globalPrompt: '',
      normalization: normalizationMode,
      inboundSystemMode: 'default',
      systemPlacement: 'system_prompt_append',
      systemPromptRules: [],
      wafSanitizer: effectiveConfig,
    },
    headers: {},
    escapeSlashes: false,
    omitSystemPromptMode: true,
    respectDataUrlEnv: false,
    customMatchTracker,
  })

  const afterPrompt = hasPrompt
    ? typeof res.body?.systemInstruction === 'string'
      ? res.body.systemInstruction
      : Array.isArray(res.body?.systemInstruction?.parts)
        ? res.body.systemInstruction.parts
            .filter((p) => isPlainObj(p) && typeof p.text === 'string')
            .map((p) => p.text)
            .join('\n\n')
        : ''
    : ''

  const afterUser = hasUser
    ? Array.isArray(res.body?.contents?.[0]?.parts)
      ? res.body.contents[0].parts
          .filter((p) => isPlainObj(p) && typeof p.text === 'string')
          .map((p) => p.text)
          .join('\n')
      : ''
    : ''

  const afterDecl = hasTool ? res.body?.tools?.[0]?.functionDeclarations?.[0] : null
  const afterTool = hasTool && typeof afterDecl?.description === 'string' ? afterDecl.description : ''

  const antigravityIdentityInjected =
    Boolean(res.body?.system_prompt_mode) ||
    /\bYou are Antigravity\b/i.test(`${afterPrompt}\n${afterUser}\n${afterTool}`)
  const toolNameUntouched = !hasTool || afterDecl?.name === toolName
  const toolSchemaUntouched = !hasTool || JSON.stringify(afterDecl?.parameters) === JSON.stringify(sentinelSchema)

  const promptChanged = afterPrompt !== prompt
  const userMessageChanged = afterUser !== userMessage
  const toolDescriptionChanged = afterTool !== toolDescription

  return {
    read_only: true,
    channel,
    normalization_mode: normalizationMode,
    effective_config: effectiveConfig,
    before: {
      prompt,
      user_message: userMessage,
      tool_description: toolDescription,
    },
    after: {
      prompt: afterPrompt,
      user_message: afterUser,
      tool_description: afterTool,
    },
    changed: promptChanged || userMessageChanged || toolDescriptionChanged,
    prompt_changed: promptChanged,
    user_message_changed: userMessageChanged,
    tool_description_changed: toolDescriptionChanged,
    rules_applied: Array.isArray(res.report?.rules_applied) ? res.report.rules_applied : [],
    custom_matches: finalizeCustomMatches(customMatchTracker),
    invariants: {
      antigravity_identity_injected: antigravityIdentityInjected,
      tool_name_untouched: toolNameUntouched,
      tool_schema_untouched: toolSchemaUntouched,
    },
  }
}
