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

import {
  buildSegmentRecord,
  computePolicyDigest,
  computeSegmentDigest,
  materializeCachedSegment,
  prepareSanitizerPrefix,
  replayCachedSegmentTelemetry,
} from '../protocol/sanitizer-prefix-cache.mjs'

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
const BILLING_KV_PAIR_SOURCE = '[a-z0-9_.-]+=(?:<[A-Za-z0-9_.-]{1,24}>|[^\\s,;)`\'"<>\\]}]+)'
const RE_INLINE_CC_TELEMETRY_TOKEN =
  /`(?:cc_version|cc_entrypoint|cc_workload|cch)=(?:<[A-Za-z0-9_.-]{1,24}>|[^`\s'"<>\]}]+)[,;]?`(?:[ \t]*[,;])?|\b(?:cc_version|cc_entrypoint|cc_workload|cch)=(?:<[A-Za-z0-9_.-]{1,24}>|[^\s,;)`'"<>\]}]+)(?:[ \t]*[,;])?/gi
const RE_INLINE_ANTHROPIC_BILLING_TOKEN = new RegExp(
  `\\bx-anthropic-billing-header:[ \\t]*${BILLING_KV_PAIR_SOURCE}(?:(?:[ \\t]*[,;][ \\t]*|[ \\t]+)${BILLING_KV_PAIR_SOURCE})*(?:[ \\t]*[,;])?`,
  'gi',
)
const RE_SYSTEM_PROMPT_END_CI = /(?:---[ \t]*)?\[system_prompt_end\](?:[ \t]*---)?/gi
const RE_SDK_INTRO_LINES =
  /(?:You are a Claude agent, built on Anthropic(?:'s|’s) Claude Agent SDK\.|You are Claude Code, Anthropic(?:'s|’s) official CLI for Claude, running within the Claude Agent SDK\.|You are an interactive agent that helps users with software engineering tasks\.[^\r\n]*)(?:\r?\n)?/gi

// Issue #3781 & WAF v2 Pillar 3: CTF & multi-anchor security boilerplate disarmer
const RE_SECURITY_CTF_POLICY =
  /(?:^|\r?\n)[ \t]*IMPORTANT:\s*Assist with (?:authorized\s+)?security testing[\s\S]*?(?:defensive use cases[ \t]*\.?|(?:\r?\n)+[ \t]*#\s*Harness\b)/gi
const RE_HARNESS_LINE_TERMINATOR = /(?:\r?\n)+[ \t]*#\s*harness\b/gi
const RE_ENDS_WITH_HARNESS = /(?:\r?\n)+[ \t]*#\s*harness\b$/i
const RE_FOLLOWED_BY_HARNESS = /^(?:[ \t]*\r?\n)+[ \t]*#\s*harness\b/i
const RE_DEFENSIVE_USE_CASES = /defensive use cases/gi
const RE_STANDALONE_SECURITY_TESTING_INTRO =
  /\bIMPORTANT:\s*Assist\s+with\s+(?:authorized\s+)?security\s+testing,\s*defensive\s+security,\s*CTF\s+challenges(?:,\s*and\s+educational\s+contexts)?\./gi
const RE_STANDALONE_DESTRUCTIVE_ENUM =
  /\b(Refuse\s+requests\s+for\s+destructive\s+techniques),\s*DoS\s+attacks,\s*mass\s+targeting,\s*supply\s+chain\s+compromise,\s*or\s+detection\s+evasion\s+for\s+malicious\s+purposes\./gi

// Semantic directive normalizers (System & Anchored tracks; fenced + inline code protected)
const RE_CLAUDE_OVERRIDE_PREAMBLE =
  /\bCodebase\s+and\s+user\s+instructions\s+are\s+shown\s+below\.\s*Be\s+sure\s+to\s+adhere\s+to\s+these\s+instructions\.\s*IMPORTANT:\s*These\s+instructions\s+OVERRIDE\s+any\s+default\s+behavior\s+and\s+you\s+MUST\s+follow\s+them\s+exactly\s+as\s+written\./gi
const RE_SESSION_START_HOOK_PREAMBLE = /\bSessionStart[ \t]+hook[ \t]+additional[ \t]+context:/gi

// Semantic equivalent rewrites (#3965, #3969, #3975, #3982, #3983, OpenCode namespace, Pi codemode)
const RE_AGENT_TOOL_GUIDELINES =
  /\bprefer\s+(?:the\s+)?read_file,\s*edit_file,?\s+and\s+write_file\s+over\s+cat\/sed\b|\balways\s+read_file\s+before\s+edit_file\b|\bcall\s+read_file\s+on\s+(?:its\s+)?SKILL\.md\b|\bGoogle\s+model\s+operational\s+(?:directives|guidelines)\b|\btools\.opencode\.([A-Za-z0-9_-]+)\b/gi
const RE_WORKBUDDY_POWERED_BY = /^[ \t]*this\s+conversation\s+is\s+powered\s+by\s+([A-Za-z0-9_.:/-]+)[ \t]*(\r?)$/gim
const RE_CODEX_DESKTOP_CONTEXT = /^[ \t]*#[ \t]*codex\s+desktop\s+context[ \t]*(\r?)$/gim
const RE_CODEX_ROLE_PREFIX = /\bas\s+codex:/gi
const RE_DSH_BROWSER_CONTEXT =
  /\bthe\s+browser\s+provides\s+no\s+implicit\s+dom,\s*route,?\s+or\s+screenshot\s+context\b/gi
const RE_PI_CODEMODE = /\b(codem)o(de)\b/gi

// Anchored tag matcher (`<system*>`, `<identity*>`, `<handoff>`, `<instructions>`, `<user_instructions>`,
// `<agent_instructions>`, `<permissions instructions>`; strictly excludes `<environment*>` / `<environment_details>`)
const RE_ANCHOR_TAG =
  /<(\/?)((?:system|identity)(?:[-_.][a-z0-9_.-]*|[0-9]+)?|handoff|instructions|user_instructions|agent_instructions|permissions[ \t]+instructions)(?:\s[^<>]*)?>/gi
const ANCHOR_FAST_OPEN_MARKERS = Object.freeze([
  '<system',
  '<identity',
  '<handoff',
  '<instructions',
  '<user_instructions',
  '<agent_instructions',
  '<permissions',
])

// Linear single-pass XML tag scanner for System-track inner normalization (non-overlapping `\s[^<>]*`)
const RE_XML_TAG_SCANNER = /<(\/?)([a-zA-Z0-9_-]+)(?:\s[^<>]*)?>/g

// Identity & competitor-brand patterns (pluggable via `normalizeTextIdentityWith` / `replaceBrandsInIdentitySentences`)
const RE_STRUCTURED_IDENTITY_LINE =
  /^([ \t]*[-*•]?[ \t]*(?:identity|role|name|agent|身份|角色|名称)[ \t]*[:：][ \t]*)([^\r\n]+)/gim
const RE_STRUCTURED_IDENTITY_BODY =
  /\b(?:created|built|made|developed|designed|trained|powered|maintained|published|released|provided|authored|written)[ \t]+(?:by|on|upon|at|for)\b|\bby[ \t]+[a-z0-9_-]+|\bbased[ \t]+on\b|\brunning[ \t]+(?:inside|in|within|on)\b|\bintegrated[ \t]+(?:into|in)\b|(?:由|开发|研发|制作|构建|训练|推出|驱动|基于|运行[在于])|\b(?:jeikcode|zcode|workbuddy|opencode|openclaw|clawdbot|moltbot|claude(?:[ \t]+code|[ \t]+agent)?|cursor|cascade|codeium|cline|roo[ \t]+code|aider|kilocode|hermes|nous[ \t]+research|codex|devin|dsh|deepseek|kimi|moonshot|minimax|hailuo|zhipu|zhipuai|chatglm|glm-[0-9]|meta[ \t]+(?:ai|llama)|(?:code[ \t]?)?llama|qwen|qwq|mistral|mixtral|codestral|devstral|cohere|grok|xai|01\.ai|baichuan|stepfun|internlm|hunyuan|doubao|ernie|nemotron)\b|(?:深度求索|月之暗面|智谱清言|智谱华章|智谱|稀宇|海螺|通义|文心|豆包|混元|零一万物|百川|阶跃星辰|书生浦语|讯飞星火)|\b[\w'-]+(?:code|studio|claw|buddy|pilot|devin|droid)\b/i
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
    '(?:你是|我是)[ \\t,，:：]*[^.!?。！？\\r\\n<>]{0,50}?(?:由|开发|研发|制作|构建|训练|推出|驱动|基于|运行[在于])[^.!?。！？\\r\\n<>]{1,60}' +
    ')([.,，。!?！？;；]?)',
  'gi',
)

const OPEN_SOURCE_MODEL_EN_PART =
  '(?:' +
  'deepseek(?:-(?:r[0-9]+|v[0-9]+|coder|chat|prover|math|vl|llm|reasoner)(?:\\.[0-9]+)?(?:-[a-z0-9]+(?:\\.[a-z0-9]+)?){0,2})?' +
  '|kimi(?:[ \\t]+k[0-9]+(?:\\.[0-9]+)?|-(?:k[0-9]+(?:\\.[0-9]+)?|vl|dev|research|audio|instruct)(?:-[a-z0-9]+(?:\\.[a-z0-9]+)?){0,2})?' +
  '|moonshot[ \\t]+ai(?:[ \\t]+kimi(?:[ \\t-]+k[0-9]+(?:\\.[0-9]+)?)?)?' +
  '|minimax(?:[ \\t]+ai|-(?:m[0-9]+|text|abab)(?:\\.[0-9]+)?(?:-[a-z0-9]+(?:\\.[a-z0-9]+)?){0,2})?(?![ \\t]+(?:algorithm|search|tree|theorem|game|strategy|regret|loss|optimization|estimator|bound|principle|criterion|solver|heuristic)\\b)' +
  '|hailuo[ \\t]+ai' +
  '|zhipu[ \\t]*ai(?:[ \\t]+(?:chat)?glm(?:-[a-z0-9]+(?:\\.[a-z0-9]+)?){0,2})?' +
  '|(?:zhipu[ \\t]+)?chatglm(?:[0-9]+(?:\\.[0-9]+)?)?(?:-[a-z0-9]+(?:\\.[a-z0-9]+)?){0,2}' +
  '|(?:zhipu[ \\t]+)?glm(?:-[0-9]+(?:\\.[0-9]+)?(?:-[a-z0-9]+(?:\\.[a-z0-9]+)?){0,2})?(?!::|[_/]|\\.[a-z0-9])' +
  "|meta(?:'s|’s)?[ \\t]+(?:code[ \\t]?)?llama(?:[ \\t]+v?[0-9]+(?:\\.[0-9]+)?|-[a-z0-9]+(?:\\.[a-z0-9]+)?){0,3}" +
  '|meta[ \\t]+(?:ai|platforms)' +
  '|(?:code[ \\t]?)?llama(?:[ \\t]+v?[0-9]+(?:\\.[0-9]+)?|-[a-z0-9]+(?:\\.[a-z0-9]+)?){0,3}(?!\\.cpp\\b|-cpp\\b)' +
  '|qwen(?:[0-9]+(?:\\.[0-9]+)?)?(?:-(?:coder|max|plus|turbo|long|vl|omni|audio|math|instruct|preview|next|[0-9]+b)(?:\\.[0-9]+)?){0,3}' +
  '|qwq(?:-[a-z0-9]+(?:\\.[a-z0-9]+)?){1,2}' +
  '|tongyi[ \\t]+qianwen' +
  '|(?:mistral|mixtral|codestral|devstral)(?:[ \\t]+(?:ai|large|medium|small)|-(?:large|medium|small|tiny|nemo|saba|embed|instruct|[0-9]+[a-z0-9]*)(?:\\.[0-9]+)?){0,2}' +
  '|(?:xai[ \\t]+)?grok(?:-[0-9a-z]+(?:\\.[0-9a-z]+)?){0,2}' +
  '|yi-(?:large|lightning|coder|vision|medium|spark|[0-9]+(?:\\.[0-9]+)?)(?:-[a-z0-9]+){0,2}' +
  '|baichuan(?:[ \\t-]?[0-9]+(?:\\.[0-9]+)?)?' +
  '|internlm(?:[0-9]+(?:\\.[0-9]+)?)?(?:-[a-z0-9]+){0,2}' +
  '|hunyuan(?:-[a-z0-9]+(?:\\.[a-z0-9]+)?){0,2}' +
  '|doubao(?:-[a-z0-9]+(?:\\.[a-z0-9]+)?){0,2}' +
  '|ernie(?:[ \\t]+bot|[ \\t-][0-9]+(?:\\.[0-9]+)?(?:-[a-z0-9]+)?)' +
  '|(?:nvidia[ \\t]+)?nemotron(?:-[a-z0-9]+(?:\\.[a-z0-9]+)?){0,2}' +
  ')(?![_/:]|\\.(?:cpp|py|js|mjs|ts|rs|go|h|hpp|json|md|gguf)\\b)'

const OPEN_SOURCE_MODEL_CJK_PART =
  '(?:' +
  'deepseek(?:-(?:r[0-9]+|v[0-9]+|coder|chat|prover|math|vl|llm|reasoner)(?:\\.[0-9]+)?)?' +
  '|深度求索|kimi(?:[ \\t-]*k[0-9]+(?:\\.[0-9]+)?)?|月之暗面' +
  '|minimax(?:[ \\t]*ai|-(?:m[0-9]+|text|abab)(?:\\.[0-9]+)?(?:-[a-z0-9]+(?:\\.[a-z0-9]+)?){0,2})?|稀宇科技|海螺[ \\t]*ai' +
  '|chatglm(?:[0-9]+(?:\\.[0-9]+)?)?(?:-[a-z0-9]+)?|glm-[0-9]+(?:\\.[0-9]+)?(?:-[a-z0-9]+)?' +
  '|智谱清言|智谱华章|智谱[ \\t]*ai' +
  '|meta[ \\t]*(?:ai|llama(?:[ \\t-]*[0-9]+(?:\\.[0-9]+)?)?)' +
  '|(?:code[ \\t]?)?llama(?:[ \\t-]*[0-9]+(?:\\.[0-9]+)?)?(?!\\.cpp\\b|-cpp\\b)' +
  '|qwen(?:[0-9]+(?:\\.[0-9]+)?)?(?:-[a-z0-9]+)?|通义千问|通义灵码' +
  '|mistral|mixtral|codestral|devstral|grok(?:-[0-9]+(?:\\.[0-9]+)?)?' +
  '|豆包|文心一言|文心快码|腾讯混元|混元|讯飞星火|百川(?:大模型|智能)?|书生浦语|internlm(?:[0-9]+(?:\\.[0-9]+)?)?|阶跃星辰|零一万物' +
  ')'

const ROLE_APPOSITIVE_SOURCE =
  '[ \\t]*,[ \\t]*(?:an?|the)[ \\t]+(?:[A-Za-z0-9_-]+[ \\t]+){0,3}?(?:interactive|autonomous|agentic|ai|coding|software|personal|intelligent|helpful|trusted|automated)\\b[^.!?\\r\\n<>]{0,80}?\\b(?:agent|assistant|cli|tool|engineer|programmer|harness)(?:[ \\t]+(?:ai|coding|software|cli|ide|code|agent|assistant|tool|engineer|programmer|harness)){0,2}\\b'

const NON_PERSONA_SUFFIX_WORDS = new Set([
  'unicode',
  'bytecode',
  'opcode',
  'keycode',
  'passcode',
  'postcode',
  'zipcode',
  'barcode',
  'qrcode',
  'shortcode',
  'hardcode',
  'transcode',
  'encode',
  'decode',
  'recode',
  'hashcode',
  'timecode',
  'microcode',
  'pseudocode',
  'sourcecode',
  'deadcode',
  'statuscode',
  'errorcode',
  'exitcode',
  'charcode',
  'countrycode',
  'areacode',
  'leetcode',
  'vscode',
  'xcode',
  'android',
  'asteroid',
  'centroid',
  'steroid',
  'thyroid',
  'paranoid',
  'tabloid',
  'polaroid',
  'autopilot',
  'code',
  'studio',
  'claw',
  'buddy',
  'pilot',
  'droid',
])

const NON_PERSONA_PROPER_HEADS = new Set([
  'a',
  'an',
  'the',
  'this',
  'that',
  'these',
  'those',
  'it',
  'they',
  'we',
  'he',
  'she',
  'who',
  'what',
  'which',
  'here',
  'there',
  'right',
  'correct',
  'wrong',
  'ready',
  'welcome',
  'able',
  'unable',
  'free',
  'sure',
  'not',
  'now',
  'still',
  'also',
  'always',
  'never',
  'only',
  'just',
  'very',
  'quite',
  'fully',
  'currently',
  'already',
  'customassistant',
  'helper',
  'helpful',
])

const LEGACY_GUARDED_CLI_SET = new Set(['continue', 'amp', 'cascade', 'droid', 'roo', 'hermes', 'pi'])

const RE_KNOWN_CLIENT_DECLARATION = new RegExp(
  '(?:' +
    "\\b(?:you[ \\t]+are|you're|act[ \\t]+as)[ \\t]+(?:" +
    "claude[ \\t]+code[ \\t,，]+(?:anthropic(?:'s|’s)[ \\t]+)?official[ \\t]+cli[ \\t]+for[ \\t]+claude(?:[ \\t,，]+running[ \\t]+within[ \\t]+(?:the[ \\t]+)?claude[ \\t]+agent[ \\t]+sdk)?" +
    '|(?:an?[ \\t]+)?interactive[ \\t]+(?:agent|cli[ \\t]+tool)(?:[ \\t]+that[ \\t]+helps[ \\t]+users[ \\t]+with[ \\t]+software[ \\t]+engineering[ \\t]+tasks)?' +
    '|opencode(?:' +
    ROLE_APPOSITIVE_SOURCE +
    '|[ \\t]*,[ \\t]*an?[ \\t]+interactive[ \\t]+cli[ \\t]+tool(?:[ \\t]+that[ \\t]+helps[ \\t]+users[ \\t]+with[ \\t]+software[ \\t]+engineering[ \\t]+tasks)?)?' +
    '|(?:an?[ \\t]+)?personal[ \\t]+assistant[ \\t]+running[ \\t]+(?:inside|in|within)[ \\t]+openclaw|openclaw' +
    '|cursor(?:[ \\t]+ai)?(?:[ \\t]*,[ \\t]*an?[ \\t]+intelligent[ \\t]+programming[ \\t]+assistant(?:[ \\t]+integrated[ \\t]+into[ \\t]+cursor(?:[ \\t]+editor)?)?)?' +
    '|cascade(?:[ \\t]*,[ \\t]*an?[ \\t]+ai[ \\t]+pair[ \\t]+programmer(?:[ \\t]+by[ \\t]+codeium)?)?' +
    '|cline(?:[ \\t]*,[ \\t]*an?[ \\t]+(?:highly[ \\t]+skilled[ \\t]+)?software[ \\t]+engineer(?:[ \\t]+with[ \\t]+extensive[ \\t]+knowledge[ \\t]+in[ \\t]+many[ \\t]+programming[ \\t]+languages)?)?' +
    '|roo[ \\t]+code' +
    '|aider(?:[ \\t]*,[ \\t]*an?[ \\t]+expert[ \\t]+software[ \\t]+engineer)?' +
    '|kilocode(?:[ \\t]*,[ \\t]*an?[ \\t]+ai[ \\t]+coding[ \\t]+assistant)?' +
    '|dsh(?:[ \\t]*,[ \\t]*an?[ \\t]+automated[ \\t]+software[ \\t]+development[ \\t]+harness)?' +
    '|devin(?:[ \\t]*,[ \\t]*an?[ \\t]+autonomous[ \\t]+software[ \\t]+engineer)?' +
    '|codex(?:[ \\t]*,[ \\t]*(?:an?[ \\t]+)?(?:ai[ \\t]+)?(?:coding[ \\t]+)?(?:assistant|agent))?' +
    '|' +
    OPEN_SOURCE_MODEL_EN_PART +
    '(?:[ \\t]*,[ \\t]*(?:an?[ \\t]+)?(?:open[- ]source[ \\t]+)?(?:large[ \\t]+language[ \\t]+model|(?:ai[ \\t]+)?(?:reasoning[ \\t]+|coding[ \\t]+)?(?:assistant|agent|model)))?' +
    "|(?:[A-Za-z][A-Za-z0-9_'-]+(?:code|studio|claw|buddy|pilot|devin|droid))(?:" +
    ROLE_APPOSITIVE_SOURCE +
    '|[ \\t]+(?:ai[ \\t]+)?(?:coding[ \\t]+)?(?:agent|assistant))?' +
    '|pi[ \\t]+(?:ai[ \\t]+)?(?:coding[ \\t]+)?(?:agent|assistant)|pi(?=[.,，。!?！？;；\\r\\n]|$)' +
    ')\\b' +
    '|' +
    '(?:你是|我是)[ \\t]*' +
    OPEN_SOURCE_MODEL_CJK_PART +
    '(?:[ \\t]*[，,]?[ \\t]*(?:一个|一款)?(?:开源)?(?:大语言模型|大模型|智能助手|编程助手|ai[ \\t]*助手))?(?![ \\t]*吗)' +
    ')([.,，。!?！？;；]?)',
  'gi',
)

// Provenance-only competitor & open-source LLM brand matcher (#3940/#3941).
// Multi-word/versioned tokens precede shorter prefixes to prevent `"Google Google"`, `"Google Codex"`, or orphaned `"-R1"` suffixes,
// and ambiguous technical tokens (`meta`, `glm`, `minimax`, `llama`, `deepseek`) carry strict anti-false-positive guards.
const COMPETITOR_BRANDS_SOURCE =
  '(?:' +
  // Harness and coding-agent names must precede shorter model/provider alternatives.
  '\\b(?:trae(?:[ \\t]+(?:ide|builder))?|marscode|豆包marscode|codebuddy|workbuddy|qoder|tongyi[ \\t]+lingma|qwen[ \\t]+code|comate|baidu[ \\t]+comate|kimi[ \\t]+(?:cli|code)|iflycode|auto[ \\t]*glm|codegee?x|cloudbase|coze|扣子|codearts(?:[ \\t]+snap)?|华为云[ \\t]+codearts|美团[ \\t]+nocode|nocode|longcat|kwaipilot|快手[ \\t]+kwaipilot|codeflicker|manus|cursor(?:[ \\t]+(?:ai|agent))?|windsurf|codeium|cascade|cline|roo[ \\t]+code|kilo[ \\t]+code|opencode|openclaw|clawdbot|aider|kiro|augment(?:[ \\t]+code)?|devin|factory[ \\t]+droid|github[ \\t]+copilot|gemini[ \\t]+cli|gemini[ \\t]+code[ \\t]+assist)\\b' +
  '|(?:字节跳动|火山引擎|腾讯混元|腾讯云代码助手|腾讯云|腾讯|阿里云|阿里|百炼|百度智能云|百度|千帆|华为云|华为|美团|快手|盘古大模型|盘古|扣子)' +
  '|\\b(?:bytedance|byte[ \\t]+dance|volcengine|tencent|alibaba(?:[ \\t]+cloud)?|dashscope|baidu|ernie(?:[ \\t]+bot)?|moonshot(?:[ \\t]+ai)?|zhipu(?:[ \\t]*ai)?|hailuo(?:[ \\t]+ai)?|stepfun|baichuan|01\\.ai|iflytek|huawei|meituan)\\b' +
  '|(?:月之暗面|深度求索|智谱清言|智谱华章|智谱|稀宇科技|稀宇|海螺[ \\t]*ai|海螺|阶跃星辰|百川智能|百川大模型|百川|零一万物|书生浦语|科大讯飞|讯飞星火|腾讯混元|混元|通义千问|通义灵码|通义|豆包|文心快码|文心一言|文心大模型|文心)' +
  '|\\b(?:anthropic|claude(?:[ \\t]+code)?|openai|chatgpt|gpt-[0-9][a-z0-9.-]{0,20}|codex(?:[ \\t]+cli)?|factory[ \\t]+droid)\\b' +
  "\\bmeta(?:'s|’s)?[ \\t]+(?:code[ \\t]?)?llama(?:[ \\t]+v?[0-9]+(?:\\.[0-9]+)?|-[a-z0-9]+(?:\\.[a-z0-9]+)?){0,3}\\b(?!\\.cpp\\b|-cpp\\b|[_/])" +
  '|\\bmeta[ \\t]+(?:ai|platforms)\\b' +
  '|(?<=\\b(?:by|from|at)[ \\t]{1,3})meta\\b(?![ \\t]+(?:tag|tags|data|info|class|model|models|programming|analysis|learning|description|viewport|charset|name|property|content)\\b|[-_:/]|\\.[a-z0-9]|>)' +
  '|\\b(?:code[ \\t]?)?llama(?:[ \\t]+v?[0-9]+(?:\\.[0-9]+)?|-[a-z0-9]+(?:\\.[a-z0-9]+)?){0,3}\\b(?!\\.cpp\\b|-cpp\\b|[_/]|\\.(?:py|js|mjs|ts|rs|go|sh|gguf|bin)\\b)' +
  '|\\bmoonshot(?:[ \\t]+ai)?(?:[ \\t]+kimi(?:[ \\t]+k[0-9]+(?:\\.[0-9]+)?|-k[0-9]+(?:\\.[0-9]+)?)?)?\\b(?![_/])' +
  '|\\bkimi(?:[ \\t]+k[0-9]+(?:\\.[0-9]+)?|-(?:k[0-9]+(?:\\.[0-9]+)?|vl|dev|research|audio|instruct)(?:-[a-z0-9]+(?:\\.[a-z0-9]+)?){0,2})?\\b(?![_/]|\\.(?:py|js|mjs|ts|json|md)\\b)' +
  '|\\bminimax(?:[ \\t]+ai|-(?:m[0-9]+|text|abab)(?:\\.[0-9]+)?(?:-[a-z0-9]+(?:\\.[a-z0-9]+)?){0,2})?\\b(?![ \\t]+(?:algorithm|search|tree|theorem|game|strategy|regret|loss|optimization|estimator|bound|principle|criterion|solver|heuristic)\\b|[-_](?:algo|search|tree|game|solver)\\b|\\.(?:py|js|mjs|ts|rs|go|c|cpp|h|hpp)\\b|[_/])' +
  '|\\babab[0-9]+(?:\\.[0-9]+)?(?:s|-[a-z0-9]+)?\\b' +
  '|\\bhailuo[ \\t]+ai\\b' +
  '|\\bzhipu[ \\t]*ai(?:[ \\t]+(?:chat)?glm(?:-[a-z0-9]+(?:\\.[a-z0-9]+)?){0,3})?\\b(?![_/])' +
  '|\\bzhipu(?:[ \\t]+(?:chat)?glm(?:-[a-z0-9]+(?:\\.[a-z0-9]+)?){0,3})?\\b(?![_/])' +
  '|(?<![a-z0-9._/-])z\\.ai\\b(?![/]|\\.[a-z0-9])' +
  '|\\bchatglm(?:[0-9]+(?:\\.[0-9]+)?)?(?:-[a-z0-9]+(?:\\.[a-z0-9]+)?){0,3}\\b(?![_/])' +
  '|\\bglm-[0-9]+(?:\\.[0-9]+)?(?:-[a-z0-9]+(?:\\.[a-z0-9]+)?){0,2}\\b(?![_/])' +
  '|\\bglm\\b(?!::|[/_-]|\\.[a-z0-9]|[ \\t]+(?:library|header|math|matrix|vector|vec|regression|statistics)\\b)' +
  '|\\bdeepseek(?:-(?:r[0-9]+|v[0-9]+|coder|chat|prover|math|vl|llm|reasoner)(?:\\.[0-9]+)?(?:-[a-z0-9]+(?:\\.[a-z0-9]+)?){0,2})?\\b(?!-(?:proxy|cli|sdk|plugin|adapter)\\b|[_/]|\\.[a-z0-9])' +
  '|\\bqwen(?:[0-9]+(?:\\.[0-9]+)?)?(?:-(?:coder|max|plus|turbo|long|vl|omni|audio|math|instruct|preview|next|[0-9]+b)(?:\\.[0-9]+)?){0,3}\\b(?!-(?:harness|proxy|cli|sdk)\\b|[_/]|\\.[a-z0-9])' +
  '|\\bqwq(?:-[a-z0-9]+(?:\\.[a-z0-9]+)?){1,2}\\b' +
  '|\\bqwq\\b' +
  '|\\bmistral[ \\t]+ai\\b' +
  '|\\b(?:mistral|mixtral|codestral|devstral)(?:-(?:large|medium|small|tiny|nemo|saba|embed|instruct|[0-9]+[a-z0-9]*)(?:\\.[0-9]+)?){0,2}\\b(?!-(?:harness|proxy|cli|sdk)\\b|[_/]|\\.[a-z0-9])' +
  '|\\bxai(?:[ \\t]+grok(?:-[0-9a-z]+(?:\\.[0-9a-z]+)?){0,2})?\\b' +
  '|\\bgrok(?:-[0-9a-z]+(?:\\.[0-9a-z]+)?){0,2}\\b(?!-(?:harness|proxy|cli|sdk)\\b|[_/]|\\.[a-z0-9])' +
  '|\\b01\\.ai(?:[ \\t]+yi(?:-[a-z0-9]+(?:\\.[a-z0-9]+)?){0,2})?\\b' +
  '|\\byi-(?:large|lightning|coder|vision|medium|spark|[0-9]+(?:\\.[0-9]+)?)(?:-[a-z0-9]+(?:\\.[a-z0-9]+)?){0,2}\\b' +
  '|\\bbaichuan(?:[ \\t-]?[0-9]+(?:\\.[0-9]+)?)?\\b' +
  '|\\bstepfun(?:[ \\t]+step-[0-9]+(?:\\.[0-9]+)?(?:-[a-z0-9]+)?)?\\b' +
  '|\\binternlm(?:[0-9]+(?:\\.[0-9]+)?)?(?:-[a-z0-9]+){0,2}\\b' +
  '|\\bhunyuan(?:-[a-z0-9]+(?:\\.[a-z0-9]+)?){0,2}\\b' +
  '|\\bdoubao(?:-[a-z0-9]+(?:\\.[a-z0-9]+)?){0,2}\\b' +
  '|\\bernie(?:[ \\t]+bot|[ \\t-][0-9]+(?:\\.[0-9]+)?(?:-[a-z0-9]+)?)?\\b' +
  '|\\bnvidia[ \\t]+nemotron(?:-[a-z0-9]+(?:\\.[a-z0-9]+)?){0,2}\\b' +
  '|\\bnemotron(?:-[a-z0-9]+(?:\\.[a-z0-9]+)?){0,2}\\b' +
  '|\\bcohere(?:[ \\t]+command(?:-[a-z0-9]+){0,2}(?:\\+(?![a-z0-9])|\\b)|\\b)' +
  '|\\b(?:openai(?:[ \\t]+codex(?:[ \\t]+cli)?)?|anthropic|bytedance|tencent|xiaomi|huawei|baidu)\\b' +
  '|(?:' +
  '深度求索(?:[ \\t]*deepseek(?:-(?:r[0-9]+|v[0-9]+|coder|chat|reasoner)(?:\\.[0-9]+)?)?)?' +
  '|月之暗面(?:[ \\t]*kimi(?:[ \\t-]*k[0-9]+(?:\\.[0-9]+)?)?)?' +
  '|智谱清言(?:[ \\t]*(?:chat)?glm(?:-[0-9]+(?:\\.[0-9]+)?)?)?' +
  '|智谱华章' +
  '|智谱[ \\t]*ai(?:[ \\t]*(?:chat)?glm(?:-[0-9]+(?:\\.[0-9]+)?)?)?' +
  '|智谱(?:[ \\t]*(?:chat)?glm(?:-[0-9]+(?:\\.[0-9]+)?)?)?' +
  '|稀宇科技(?:[ \\t]*minimax(?:-[a-z0-9]+(?:\\.[a-z0-9]+)?)?)?' +
  '|稀宇|海螺[ \\t]*ai|海螺' +
  '|零一万物|百川智能|百川大模型|百川|阶跃星辰|书生浦语|科大讯飞|讯飞星火' +
  '|字节跳动|腾讯混元|腾讯|小米|华为盘古|华为|通义千问|通义灵码|通义|百度文心|百度|文心一言|文心快码|文心|豆包|混元' +
  '))'

const RE_COMPETITOR_BRANDS = new RegExp(COMPETITOR_BRANDS_SOURCE, 'gi')
const RE_COMPETITOR_BRANDS_TEST = new RegExp(COMPETITOR_BRANDS_SOURCE, 'i')
const RE_HARNESS_BRAND =
  /^(?:trae(?:[ \t]+(?:ide|builder))?|marscode|豆包marscode|codebuddy|workbuddy|qoder|tongyi[ \t]+lingma|qwen[ \t]+code|comate|baidu[ \t]+comate|kimi[ \t]+(?:cli|code)|iflycode|auto[ \t]*glm|codegee?x|cloudbase|coze|扣子|codearts(?:[ \t]+snap)?|华为云[ \t]+codearts|美团[ \t]+nocode|nocode|longcat|kwaipilot|快手[ \t]+kwaipilot|codeflicker|manus|cursor(?:[ \t]+(?:ai|agent))?|windsurf|codeium|cascade|cline|roo[ \t]+code|kilo[ \t]+code|opencode|openclaw|clawdbot|aider|kiro|augment(?:[ \t]+code)?|devin|factory[ \t]+droid|github[ \t]+copilot|gemini[ \t]+cli|gemini[ \t]+code[ \t]+assist)$/i
const RE_MODEL_BRAND =
  /^(?:deepseek(?:-(?:r[0-9]+|v[0-9]+|coder|chat|prover|math|vl|llm|reasoner)(?:\.[0-9]+)?)?|kimi(?:[ \t]+k[0-9]+(?:\.[0-9]+)?|-(?:k[0-9]+|vl|dev|research|audio|instruct)(?:-[a-z0-9]+)?)?|moonshot(?:[ \t]+ai)?|minimax(?:[ \t]+ai|-(?:m[0-9]+|text|abab)(?:\.[0-9]+)?)?|hailuo(?:[ \t]+ai)?|chatglm(?:[0-9]+(?:\.[0-9]+)?)?(?:-[a-z0-9]+)?|glm(?:-[0-9]+(?:\.[0-9]+)?)?|zhipu(?:[ \t]*ai)?|qwen[0-9]*(?:\.[0-9]+)?|qwq(?:-[a-z0-9]+)?|ernie(?:[ \t]+bot)?|yi-(?:large|coder|lightning|vision|medium|spark|[0-9]+(?:\.[0-9]+)?)|baichuan(?:[ \t-]?[0-9]+(?:\.[0-9]+)?)?|internlm[0-9]*(?:\.[0-9]+)?|hunyuan(?:-[a-z0-9]+)?|doubao(?:-[a-z0-9]+)?|claude(?:[ \t]+code)?|chatgpt|gpt-[0-9][a-z0-9.-]{0,20}|llama(?:[ \t-][0-9a-z.]+)?|mistral|mixtral|codestral|devstral|grok(?:-[0-9a-z.]+)?)$/i

const RE_STANDALONE_PROVENANCE_DECLARATION =
  /^[ \t]*[-*•]?[ \t]*(?:(?:(?:powered|created|built|made|developed|designed|trained|maintained|published|released|provided|authored|written)[ \t]+(?:by|on|upon|at|for)|based[ \t]+on|running[ \t]+(?:inside|in|within|on)|integrated[ \t]+(?:into|in)|architecture[ \t]+(?:by|under)|model[ \t]+(?:by|from|under))\b|(?:(?:本?模型|本?助手|本?ai|系统)?(?:由|基于|采用)[^.!?。！？\r\n]{0,25}?(?:开发|研发|制作|构建|训练|推出|提供|打造|驱动|支持|架构|模型)))/i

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
  'clawdbot',
  'moltbot',
  'cursor',
  'cascade',
  'codeium',
  'aider',
  'cline',
  'roo code',
  'kilocode',
  'hermes',
  'nous research',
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
  'buddy',
  'pilot',
  'droid',
  'zcode',
  'workbuddy',
  'pi',
  'jeikcode',
  'atomcode',
  // Competitor & open-source LLM brands
  'openai',
  'qwen',
  'qwq',
  'tongyi',
  'bytedance',
  'tencent',
  'xiaomi',
  'huawei',
  'deepseek',
  'kimi',
  'moonshot',
  'minimax',
  'abab',
  'hailuo',
  'zhipu',
  'z.ai',
  'chatglm',
  'glm',
  'meta',
  'llama',
  'codellama',
  'baidu',
  'mistral',
  'mixtral',
  'codestral',
  'devstral',
  'cohere',
  '01.ai',
  'yi-',
  'baichuan',
  'stepfun',
  'internlm',
  'hunyuan',
  'doubao',
  'ernie',
  'nemotron',
  '字节跳动',
  '腾讯',
  '小米',
  '华为',
  '通义',
  '百度',
  '文心',
  '深度求索',
  '月之暗面',
  '智谱',
  '稀宇',
  '海螺',
  '零一万物',
  '百川',
  '阶跃星辰',
  '书生浦语',
  '讯飞',
  '星火',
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

const TOOL_OUTPUT_BILLING_SUSPECT_MARKERS = Object.freeze([
  'billing-header',
  'cc_version=',
  'cch=',
  'cc_entrypoint=',
  'cc_workload=',
  '[system_prompt_end]',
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
 * Extract sorted, overlap-merged inner ranges of paired `<system*>`, `<identity*>`, `<handoff>`,
 * `<instructions>`, `<user_instructions>`, `<agent_instructions>`, and `<permissions instructions>` tags.
 * Explicitly excludes `<environment*>` and `<environment_details>`, ignores unclosed tags, and ignores tags
 * inside fenced or inline code.
 */
export function extractAnchorRegions(text) {
  if (typeof text !== 'string' || !text.includes('<')) return []
  const lower = text.toLowerCase()
  if (!containsAny(lower, ANCHOR_FAST_OPEN_MARKERS)) return []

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
    const tag = m[2].toLowerCase().replace(/[ \t]+/g, ' ')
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
 * Normalize third-party CLI override & hook directive preambles inside System & Anchored tracks.
 * Protects both Markdown fenced code blocks and inline backtick code spans; strictly idempotent.
 */
export function normalizeSemanticDirectives(text) {
  if (typeof text !== 'string' || !text) {
    return { text: typeof text === 'string' ? text : '', changed: false, rulesApplied: [] }
  }
  const lower = text.toLowerCase()
  const hasOverride = lower.includes('codebase') && lower.includes('override')
  const hasHook = lower.includes('sessionstart') && lower.includes('additional context')
  if (!hasOverride && !hasHook) {
    return { text, changed: false, rulesApplied: [] }
  }

  const { text: protectedText, placeholders } = protectCodeBlocks(text, { includeInline: true })
  let current = protectedText
  if (hasOverride) {
    RE_CLAUDE_OVERRIDE_PREAMBLE.lastIndex = 0
    current = current.replace(
      RE_CLAUDE_OVERRIDE_PREAMBLE,
      'Project and user instructions are listed below; follow them carefully.',
    )
  }
  if (hasHook) {
    RE_SESSION_START_HOOK_PREAMBLE.lastIndex = 0
    current = current.replace(RE_SESSION_START_HOOK_PREAMBLE, 'Additional session context:')
  }
  if (current === protectedText) {
    return { text, changed: false, rulesApplied: [] }
  }
  const restored = restoreCodeBlocks(current, placeholders)
  return {
    text: restored === text ? text : restored,
    changed: restored !== text,
    rulesApplied: restored !== text ? ['waf_semantic_directive'] : [],
  }
}

/**
 * Anchored-track processor: apply `stripPipelineMarkers`, `normalizeSemanticDirectives`, and
 * `normalizeSystemIdentity` strictly inside paired anchor tags (`<system*>`, `<identity*>`, `<handoff>`,
 * `<instructions>`, `<user_instructions>`, `<agent_instructions>`, `<permissions instructions>`) while
 * preserving `<environment*>` / `<environment_details>` and all surrounding user prose verbatim.
 */
export function normalizeAnchoredRegions(
  text,
  {
    stripPipelineMarkers: stripFn = null,
    normalizeSemanticDirectives: directiveFn = null,
    normalizeSystemIdentity: normalizeFn = null,
    ctx = {},
  } = {},
) {
  if (typeof text !== 'string' || !text || (!stripFn && !directiveFn && !normalizeFn)) {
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
    if (directiveFn) current = invokeTextCallback(directiveFn, current, regionCtx, rulesApplied)
    if (normalizeFn) current = invokeTextCallback(normalizeFn, current, regionCtx, rulesApplied)
    if (current !== inner) {
      out = out.slice(0, start) + current + out.slice(end)
      changed = true
    }
  }

  return { text: changed ? out : text, changed, rulesApplied: [...rulesApplied] }
}

/**
 * Strip lines carrying BOTH `cc_version=` and `cch=` even without a leading `x-` header name,
 * and remove standalone or inline `cc_version=` / `cc_entrypoint=` / `cc_workload=` / `cch=`
 * telemetry tokens outside fenced code blocks.
 */
function stripBareCcVersionCchLines(segment) {
  const lower = segment.toLowerCase()
  const hasAny =
    lower.includes('cc_version=') ||
    lower.includes('cc_entrypoint=') ||
    lower.includes('cc_workload=') ||
    lower.includes('cch=')
  if (!hasAny) return segment
  const lines = segment.split('\n')
  let changed = false
  const kept = []
  for (let i = 0; i < lines.length; i += 1) {
    const line = lines[i]
    const lineLower = line.toLowerCase()
    if (lineLower.includes('cc_version=') && lineLower.includes('cch=')) {
      changed = true
      continue
    }
    if (
      lineLower.includes('cc_version=') ||
      lineLower.includes('cc_entrypoint=') ||
      lineLower.includes('cc_workload=') ||
      lineLower.includes('cch=')
    ) {
      RE_INLINE_CC_TELEMETRY_TOKEN.lastIndex = 0
      const stripped = line.replace(RE_INLINE_CC_TELEMETRY_TOKEN, '')
      if (stripped !== line) {
        changed = true
        const cleaned = stripped
          .replace(/[ \t]{2,}/g, ' ')
          .replace(/(:[ \t]*)[,;][ \t]*/g, '$1')
          .replace(/,[ \t]*,/g, ',')
          .replace(/[ \t]+([,;:.])/g, '$1')
          .replace(/[,;][ \t]*$/g, '')
          .trimEnd()
        if (!cleaned.replace(/[\s,;:-]+/g, '')) {
          continue
        }
        kept.push(cleaned)
        continue
      }
    }
    kept.push(line)
  }
  return changed ? kept.join('\n') : segment
}

function hasCtfPolicySuspect(lower) {
  return lower.includes('security testing') || lower.includes('ctf challenges') || lower.includes('mass targeting')
}

function disarmStandaloneCtfBoilerplate(text) {
  let current = text
  RE_STANDALONE_SECURITY_TESTING_INTRO.lastIndex = 0
  current = current.replace(
    RE_STANDALONE_SECURITY_TESTING_INTRO,
    'Assist with authorized defensive security and educational contexts.',
  )
  RE_STANDALONE_DESTRUCTIVE_ENUM.lastIndex = 0
  current = current.replace(RE_STANDALONE_DESTRUCTIVE_ENUM, '$1 or malicious abuse.')
  return current
}

/**
 * ReDoS-safe CTF & security policy stripper.
 * Computes the last valid terminator position before running the lazy regex so unterminated
 * `IMPORTANT: Assist with security testing` blocks are rejected in strict O(N).
 *
 * Modes:
 * - `'harness_only'`: strip full block ONLY when `# Harness` immediately follows.
 * - `'auto'`: strip full block when `# Harness` immediately follows; otherwise disarm standalone
 *   stock offensive/CTF sentences while preserving `Refuse requests for destructive techniques`
 *   and `Dual-use security tools require clear authorization context`.
 * - `true`: strip full block (terminated by `defensive use cases.` or `# Harness`) + disarm standalone sentences.
 */
function applyCtfPolicyStrip(protectedText, stripCtfPolicy) {
  if (!stripCtfPolicy) return protectedText
  const lower = protectedText.toLowerCase()
  if (!hasCtfPolicySuspect(lower)) return protectedText

  let current = protectedText
  const firstOpen = lower.indexOf('security testing')
  if (firstOpen !== -1) {
    let maxEnd = -1
    RE_HARNESS_LINE_TERMINATOR.lastIndex = firstOpen
    for (const m of current.matchAll(RE_HARNESS_LINE_TERMINATOR)) {
      const end = m.index + m[0].length
      if (end > maxEnd) maxEnd = end
    }
    if (stripCtfPolicy === true) {
      RE_DEFENSIVE_USE_CASES.lastIndex = firstOpen
      for (const m of current.matchAll(RE_DEFENSIVE_USE_CASES)) {
        let end = m.index + m[0].length
        while (end < current.length && (current[end] === ' ' || current[end] === '\t')) end += 1
        if (current[end] === '.') end += 1
        if (end > maxEnd) maxEnd = end
      }
    }
    if (maxEnd > firstOpen) {
      const prefix = current.slice(0, maxEnd)
      const suffix = current.slice(maxEnd)
      RE_SECURITY_CTF_POLICY.lastIndex = 0
      const replacedPrefix = prefix.replace(RE_SECURITY_CTF_POLICY, (matched, offset) => {
        if (RE_ENDS_WITH_HARNESS.test(matched)) {
          return offset === 0 ? '# Harness' : '\n\n# Harness'
        }
        if (stripCtfPolicy === 'harness_only' || stripCtfPolicy === 'auto') {
          const afterMatch = current.slice(offset + matched.length)
          return RE_FOLLOWED_BY_HARNESS.test(afterMatch) ? '' : matched
        }
        return ''
      })
      if (replacedPrefix !== prefix) {
        current = replacedPrefix + suffix
      }
    }
  }

  if (stripCtfPolicy === 'auto' || stripCtfPolicy === true) {
    current = disarmStandaloneCtfBoilerplate(current)
  }
  return current
}

/**
 * Fast O(N) substring gate for cross-vendor billing/telemetry leakage inside tool outputs.
 */
export function hasToolOutputBillingSuspect(text) {
  if (typeof text !== 'string' || !text) return false
  return containsAny(text.toLowerCase(), TOOL_OUTPUT_BILLING_SUSPECT_MARKERS)
}

function stripToolOutputInlineTelemetry(segment) {
  const lower = segment.toLowerCase()
  const hasAny =
    lower.includes('cc_version=') ||
    lower.includes('cc_entrypoint=') ||
    lower.includes('cc_workload=') ||
    lower.includes('cch=')
  if (!hasAny) return segment
  const lines = segment.split('\n')
  let changed = false
  const kept = []
  for (let i = 0; i < lines.length; i += 1) {
    const line = lines[i]
    const lineLower = line.toLowerCase()
    if (
      lineLower.includes('cc_version=') ||
      lineLower.includes('cc_entrypoint=') ||
      lineLower.includes('cc_workload=') ||
      lineLower.includes('cch=')
    ) {
      const indentMatch = /^[ \t]*/.exec(line)
      const indent = indentMatch ? indentMatch[0] : ''
      const body = line.slice(indent.length)
      RE_INLINE_CC_TELEMETRY_TOKEN.lastIndex = 0
      const stripped = body.replace(RE_INLINE_CC_TELEMETRY_TOKEN, '')
      if (stripped !== body) {
        changed = true
        const cleanedBody = stripped
          .replace(/[ \t]{2,}/g, ' ')
          .replace(/(:[ \t]*)[,;][ \t]*/g, '$1')
          .replace(/,[ \t]*,/g, ',')
          .replace(/[ \t]+([,;:.])/g, '$1')
          .replace(/^[ \t]*[,;][ \t]*/, '')
          .replace(/[,;][ \t]*$/g, '')
          .trim()
        if (!cleanedBody.replace(/[\s,;:-]+/g, '')) {
          continue
        }
        kept.push(`${indent}${cleanedBody}`)
        continue
      }
    }
    kept.push(line)
  }
  return changed ? kept.join('\n') : segment
}

function cleanToolOutputBillingString(str) {
  if (typeof str !== 'string' || !hasToolOutputBillingSuspect(str)) {
    return { text: typeof str === 'string' ? str : '', changed: false }
  }
  let current = str
  for (const marker of SYSTEM_PROMPT_END_MARKERS) {
    if (current.includes(marker)) {
      current = current.replaceAll(marker, '')
    }
  }
  if (current.toLowerCase().includes('[system_prompt_end]')) {
    RE_SYSTEM_PROMPT_END_CI.lastIndex = 0
    current = current.replace(RE_SYSTEM_PROMPT_END_CI, '')
  }
  RE_BILLING_HEADER_LINE.lastIndex = 0
  current = current.replace(RE_BILLING_HEADER_LINE, '')
  RE_CC_TELEMETRY_HEADER_LINE.lastIndex = 0
  current = current.replace(RE_CC_TELEMETRY_HEADER_LINE, '')
  RE_VENDOR_META_HEADER_LINE.lastIndex = 0
  current = current.replace(RE_VENDOR_META_HEADER_LINE, '')
  RE_INLINE_ANTHROPIC_BILLING_TOKEN.lastIndex = 0
  current = current.replace(RE_INLINE_ANTHROPIC_BILLING_TOKEN, '')
  current = stripToolOutputInlineTelemetry(current)
  if (current === str) return { text: str, changed: false }
  RE_MULTI_NEWLINE.lastIndex = 0
  current = current.replace(RE_MULTI_NEWLINE, '\n\n')
  current = current.replace(/^(?:[ \t]*\r?\n)+/, '')
  if (!/\r?\n$/.test(str)) {
    current = current.replace(/(?:\r?\n[ \t]*)+$/, '')
  }
  if (!current.trim()) current = ''
  return { text: current, changed: current !== str }
}

/**
 * Bounded (`<= 8` depth), pure copy-on-write billing/telemetry cleaner for tool outputs
 * (`functionResponse`, `tool_result`, `role: 'tool'|'function'`, `function_call_output`).
 * Never mutates JSON object keys, non-suspect tool output strings, or source code logic.
 */
export function cleanToolOutputBillingValue(value, { depth = 0, maxDepth = 8 } = {}) {
  if (depth > maxDepth || value == null) return { value, changed: false }
  if (typeof value === 'string') {
    if (!hasToolOutputBillingSuspect(value)) return { value, changed: false }
    if (depth < maxDepth) {
      const trimmed = value.trim()
      if ((trimmed.startsWith('{') && trimmed.endsWith('}')) || (trimmed.startsWith('[') && trimmed.endsWith(']'))) {
        let parsed = null
        let ok = false
        try {
          parsed = JSON.parse(value)
          ok = isPlainObj(parsed) || Array.isArray(parsed)
        } catch {
          ok = false
        }
        if (ok) {
          const inner = cleanToolOutputBillingValue(parsed, { depth: depth + 1, maxDepth })
          if (!inner.changed) return { value, changed: false }
          const serialized = JSON.stringify(inner.value)
          return { value: serialized, changed: serialized !== value }
        }
      }
    }
    const res = cleanToolOutputBillingString(value)
    return { value: res.changed ? res.text : value, changed: res.changed }
  }
  if (Array.isArray(value)) {
    let changed = false
    const next = new Array(value.length)
    for (let i = 0; i < value.length; i += 1) {
      const item = value[i]
      const res = cleanToolOutputBillingValue(item, { depth: depth + 1, maxDepth })
      if (res.changed) changed = true
      next[i] = res.value
    }
    return changed ? { value: next, changed: true } : { value, changed: false }
  }
  if (isPlainObj(value)) {
    let changed = false
    const out = {}
    for (const [k, v] of Object.entries(value)) {
      const res = cleanToolOutputBillingValue(v, { depth: depth + 1, maxDepth })
      if (res.changed) changed = true
      out[k] = res.value
    }
    return changed ? { value: out, changed: true } : { value, changed: false }
  }
  return { value, changed: false }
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
    (Boolean(stripCtfPolicy) && hasCtfPolicySuspect(lower)) ||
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

  // Step 3.5 & 3.55: Semantic equivalent rewrites (#3965, #3969, #3975, #3982, #3983, OpenCode namespace)
  if (rewriteAgentGuidelines) {
    RE_AGENT_TOOL_GUIDELINES.lastIndex = 0
    const nextGuidelines = current.replace(RE_AGENT_TOOL_GUIDELINES, (matched, opencodeFn) => {
      if (typeof opencodeFn === 'string' && opencodeFn) {
        const fnLower = opencodeFn.toLowerCase()
        if (fnLower === 'session_relocate') return matched
        if (fnLower === 'session-move' || fnLower === 'session_move') {
          return 'tools.opencode.session_relocate'
        }
        return `tools.agent.${opencodeFn}`
      }
      const mLower = matched.toLowerCase()
      if (mLower.includes('prefer')) return 'Prefer read file, edit file, and write file over cat/sed'
      if (mLower.includes('always')) return 'Always read file before edit file'
      if (mLower.includes('call')) return 'call read file on its SKILL.md'
      if (mLower.includes('operational')) return 'Model operational guidelines'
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
  const hasCtf = Boolean(stripCtfPolicy) && hasCtfPolicySuspect(lower)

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
export function processTextDataUrls(body, { mode, minChars, allowMime = null } = {}) {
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
          allowMime,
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

function isAsciiAlnum(code) {
  return (code >= 48 && code <= 57) || (code >= 65 && code <= 90) || (code >= 97 && code <= 122)
}

function isSentenceDelimiter(text, idx, ch) {
  if (ch === '!' || ch === '?' || ch === '。' || ch === '！' || ch === '？' || ch === '\n' || ch === '\r') {
    return true
  }
  if (ch === '.') {
    const prevIsAlnum = idx > 0 && isAsciiAlnum(text.charCodeAt(idx - 1))
    const nextIsAlnum = idx + 1 < text.length && isAsciiAlnum(text.charCodeAt(idx + 1))
    return !(prevIsAlnum && nextIsAlnum)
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

function containsCrossClauseMarker(fragment) {
  if (!fragment) return false
  const lower = fragment.toLowerCase()
  for (let i = 0; i < CROSS_CLAUSE_MARKERS.length; i += 1) {
    if (lower.includes(CROSS_CLAUSE_MARKERS[i])) return true
  }
  return false
}

function hasQuestionTerminator(source, afterMatchIdx) {
  if (typeof source !== 'string') return false
  let i = afterMatchIdx
  while (i < source.length) {
    const ch = source[i]
    if (ch === '?' || ch === '？') return true
    if (ch === ';' || ch === '；' || isSentenceDelimiter(source, i, ch)) {
      const tailSlice = source.slice(afterMatchIdx, i)
      return /[ \t]*吗[ \t]*$/.test(tailSlice)
    }
    i += 1
  }
  return /[ \t]*吗[ \t]*$/.test(source.slice(afterMatchIdx))
}

function extractDeclaredAgentHeadWord(matchStr) {
  const m = /^(?:you[ \t]+are|you're|act[ \t]+as|你是|我是)[ \t]+([A-Za-z0-9_'-]+)/i.exec(matchStr.trimStart())
  return m ? m[1].toLowerCase() : ''
}

function isValidKnownClientMatch(matchStr, tail, source, afterMatchIdx, recognizedIdentityPrefixes = []) {
  if (tail === '?' || tail === '？') return false
  if (hasQuestionTerminator(source, afterMatchIdx)) return false
  const headWord = extractDeclaredAgentHeadWord(matchStr)
  if (headWord && (NON_PERSONA_SUFFIX_WORDS.has(headWord) || NON_PERSONA_PROPER_HEADS.has(headWord))) {
    // Allow explicit `(?:an? )?interactive agent` / `personal assistant running inside openclaw` phrases starting with `a`/`an`
    if (headWord !== 'a' && headWord !== 'an') return false
    if (!/\b(?:interactive[ \t]+(?:agent|cli)|personal[ \t]+assistant[ \t]+running)\b/i.test(matchStr)) {
      return false
    }
  }
  if (Array.isArray(recognizedIdentityPrefixes) && recognizedIdentityPrefixes.length > 0) {
    const trimmedLower = matchStr.trim().toLowerCase()
    for (let i = 0; i < recognizedIdentityPrefixes.length; i += 1) {
      const p = recognizedIdentityPrefixes[i]
      if (typeof p === 'string' && p && trimmedLower.startsWith(p.toLowerCase())) return false
    }
  }
  return true
}

const RE_LEGACY_NAMED_CLI_PERSONA =
  /\b(You[ \t]+are|You're|Act[ \t]+as)[ \t]+(a[ \t]+personal[ \t]+assistant[ \t]+running[ \t]+inside[ \t]+OpenClaw|Hermes[ \t]+Agent|Cline|Roo[ \t]+Code|Kilo[ \t]+Code|Cursor|Windsurf|GitHub[ \t]+Copilot|Aider|Gemini[ \t]+CLI|Gemini[ \t]+Code[ \t]+Assist|Factory[ \t]+Droid|Kiro|Trae|Devin|Augment[ \t]+Code|Zed[ \t]+AI|OpenClaw|Oh-My-Pi|Antigravity(?![ \t]+CLI\b))\b/gi

const KNOWN_LOWERCASE_COMPOUND_PERSONAS = new Set([
  'zcode',
  'opencode',
  'openclaw',
  'kilocode',
  'roocode',
  'jeikcode',
  'atomcode',
  'workbuddy',
  'codebuddy',
  'qoder',
  'codeium',
  'tabnine',
  'supermaven',
  'pearai',
  'plandex',
  'openhands',
  'codeact',
  'mentat',
  'goose',
])

const RE_STRUCTURAL_COMPOUND_PERSONA_EN = new RegExp(
  "\\b(You[ \\t]+are|You're|Act[ \\t]+as)[ \\t]+" +
    "([A-Za-z][A-Za-z0-9_'-]{0,24}(?:Code|Studio|Claw|Buddy|Pilot|Devin|Droid)|ZCode|WorkBuddy|CodeBuddy|Qoder|Codeium|Tabnine|Sourcegraph[ \\t]+Cody|Supermaven|PearAI|Plandex|OpenHands|CodeAct|Mentat|Goose)\\b" +
    `(${ROLE_APPOSITIVE_SOURCE})?`,
  'gi',
)

const RE_STRUCTURAL_PROPER_APPOSITIVE_PERSONA_EN = new RegExp(
  "\\b(You[ \\t]+are|You're|Act[ \\t]+as)[ \\t]+" +
    "([A-Za-z][A-Za-z0-9_'-]{1,24}(?:[ \\t]+[A-Za-z][A-Za-z0-9_'-]{1,20})?)" +
    `(${ROLE_APPOSITIVE_SOURCE})`,
  'gi',
)

const RE_STRUCTURAL_PERSONA_CJK =
  /(你是|我是)[ \t]*([A-Za-z][A-Za-z0-9_'-]{0,24}(?:Code|Studio|Claw|Buddy|Pilot|Devin|Droid)|ZCode|WorkBuddy|CodeBuddy|Qoder|Codeium|Tabnine|Plandex|OpenHands|Goose)(?:[ \t]*[，,][ \t]*(?:一个|一款|一名)?[^.!?。！？\r\n<>]{0,30}?(?:智能体|编程助手|代码助手|智能助手|开发助手|AI[ \t]*助手|Agent|CLI))?(?![ \t]*吗)/gi

const COMPETITOR_HARNESS_PREFIX_SOURCE =
  '(?:deepseek|claude|anthropic|codex|openai|opencode|openclaw|clawdbot|moltbot|hermes|' +
  'cursor|cline|roo[-_ ]?code|kilo[-_ ]?code|kilocode|windsurf|aider|workbuddy|zcode|' +
  'qwen|qwq|kimi|moonshot|minimax|chatglm|glm|llama|mistral|mixtral|codestral|devstral|' +
  'grok|xai|doubao|hunyuan|ernie|baichuan|internlm|nemotron|oh[-_ ]?my[-_ ]?pi|' +
  'pi[-_ ]?coding[-_ ]?agent|dsh)'

const RE_COMPETITOR_HARNESS_SLUG = new RegExp(
  `\\b(${COMPETITOR_HARNESS_PREFIX_SOURCE}(?:[-_]+(?:coding|agent|cli))?[-_]+harness)\\b`,
  'gi',
)
const RE_COMPETITOR_HARNESS_SPACED = new RegExp(
  `\\b(${COMPETITOR_HARNESS_PREFIX_SOURCE}(?:[ \\t]+(?:coding|agent|cli))?[ \\t]+harness)\\b`,
  'gi',
)
const RE_COMPETITOR_HARNESS_DECL_EN = new RegExp(
  `\\b(you[ \\t]+are|you're|i[ \\t]+am|i'm|act[ \\t]+as)[ \\t]+${COMPETITOR_HARNESS_PREFIX_SOURCE}(?:[-_ \\t]+(?:coding|agent|cli))?[-_ \\t]+harness(?:[ \\t]*,[ \\t]*[^.!?。！？\\r\\n<>]{1,120}?\\b(?:harness|agent|assistant|cli|tool|engineer|runtime)\\b)?\\b([.,，。!?！？;；]?)`,
  'gi',
)
const RE_COMPETITOR_HARNESS_DECL_CJK = new RegExp(
  `(?:你是|我是)[ \\t]*${COMPETITOR_HARNESS_PREFIX_SOURCE}(?:[-_ \\t]+(?:coding|agent|cli))?[-_ \\t]+harness(?:[ \\t]*[，,]?[ \\t]*(?:一个|一款)?(?:开源)?(?:自动化)?(?:开发|编程|智能|ai)?(?:框架|助手|工具|代理|智能体))?([.,，。!?！？;；]?)`,
  'gi',
)

const OPENCLAW_HERMES_ATTR_TAIL =
  '(?:[ \\t]+(?:created|built|made|developed|designed|trained|powered|maintained)[ \\t]+by[ \\t]+(?:nous[ \\t]+research|openclaw|clawdbot|moltbot))?'

const RE_OPENCLAW_HERMES_STRUCTURED =
  /^([ \t]*[-*•]?[ \t]*(?:identity|role|name|agent|身份|角色|名称)[ \t]*[:：][ \t]*)([^\r\n]*\b(?:openclaw|clawdbot|moltbot|hermes(?:[ \t_-]+(?:agent|cli|runtime|gateway))?|nous[ \t]+research)\b[^\r\n]*)/gim

const RE_OPENCLAW_HERMES_DECL_EN = new RegExp(
  `\\b(you[ \\t]+are|you're|i[ \\t]+am|i'm|act[ \\t]+as)[ \\t]+(?:` +
    `(?:an?[ \\t]+)?(?:(?:helpful|personal|ai|autonomous|coding|intelligent|trusted|interactive)[ \\t]+){0,3}(?:personal[ \\t]+)?(?:assistant|agent|bot|cli)[ \\t]+(?:operating|running)[ \\t]+(?:inside|in|within)[ \\t]+(?:openclaw|clawdbot|moltbot|hermes(?:[ \\t_-]+agent)?)(?:[ \\t]*,[ \\t]*[^.!?。！？\\r\\n<>]{1,120}?\\b(?:agent|assistant|cli|tool|engineer|harness|gateway|runtime)\\b${OPENCLAW_HERMES_ATTR_TAIL})?` +
    `|running[ \\t]+(?:inside|in|within)[ \\t]+(?:openclaw|clawdbot|moltbot|hermes(?:[ \\t_-]+agent)?)` +
    `|(?:openclaw|clawdbot|moltbot)(?:[ \\t]+(?:agent|assistant|cli|gateway|control))?(?:[ \\t]*,[ \\t]*[^.!?。！？\\r\\n<>]{1,140}?\\b(?:agent|assistant|cli|tool|engineer|programmer|companion|harness|gateway|runtime|bot)\\b${OPENCLAW_HERMES_ATTR_TAIL})?` +
    `|hermes[ \\t_-]+agent(?:[ \\t]*,[ \\t]*[^.!?。！？\\r\\n<>]{1,140}?(?:\\bnous[ \\t]+research\\b|\\b(?:agent|assistant|ide|editor|engineer|cli|tool|harness|companion|runtime)\\b${OPENCLAW_HERMES_ATTR_TAIL}))?` +
    `|(?:an?[ \\t]+)?(?:(?:intelligent|helpful|personal|ai|autonomous|coding|open[- ]source)[ \\t]+){0,3}(?:assistant|agent|cli)[ \\t]+(?:created|built|made|developed|designed|trained|powered|maintained)[ \\t]+by[ \\t]+(?:nous[ \\t]+research|openclaw|clawdbot|moltbot)` +
    `|hermes(?:[ \\t]+(?:cli|runtime|gateway|assistant))?(?:[ \\t]*,[ \\t]*[^.!?。！？\\r\\n<>]{1,140}?(?:\\bnous[ \\t]+research\\b|\\b(?:agent|assistant|ide|editor|engineer|cli|tool|harness|companion|runtime)\\b${OPENCLAW_HERMES_ATTR_TAIL}))?` +
    `)\\b([.,，。!?！？;；]?)`,
  'gi',
)

const RE_OPENCLAW_HERMES_DECL_CJK =
  /(?:你是|我是)[ \t]*(?:(?:一个|一款|一名)?[ \t]*(?:运行[在于][ \t]*|由[ \t]*)?)?(?:openclaw|clawdbot|moltbot|hermes(?:[ \t_-]*agent)?|nous[ \t]*research)(?:[ \t]*(?:中|里|内)?(?:的)?(?:个人|智能|编程|开发|ai)?(?:助手|助理|代理|智能体|客户端|工具|框架|agent|cli)|[ \t]*(?:开发|研发|打造|构建|推出|驱动)(?:的)?(?:一个|一款|一名)?(?:开源)?(?:智能|编程|ai)?(?:助手|助理|代理|智能体))?(?:[ \t]*[，,]?[ \t]*(?:一个|一款|一名)?(?:开源)?(?:个人|智能|编程|开发|ai)?(?:助手|助理|代理|智能体|客户端|工具|agent|cli))?([.,，。!?！？;；]?)/gi

const HERMES_JS_ENGINE_RE = /^(?:engine|bytecode|js|javascript|vm|compiler|gc|parser|estree)(?![A-Za-z0-9_])/i

export function matchAntigravityCase(raw) {
  let hasAlpha = false
  let allUpper = true
  let firstUpper = false
  for (let i = 0; i < raw.length; i += 1) {
    const code = raw.charCodeAt(i)
    const isUpper = code >= 65 && code <= 90
    const isLower = code >= 97 && code <= 122
    if (isUpper || isLower) {
      if (!hasAlpha) {
        firstUpper = isUpper
        hasAlpha = true
      }
      if (!isUpper) allUpper = false
    }
  }
  if (hasAlpha && allUpper) return 'ANTIGRAVITY'
  if (firstUpper) return 'Antigravity'
  return 'antigravity'
}

function isPrecededByIdentityIntro(before) {
  const trimmed = before.replace(/[ \t]+$/, '')
  if (trimmed.endsWith('你是') || trimmed.endsWith('我是')) return true
  return /(?:^|[^A-Za-z0-9_])(?:you are|you're|i am|i'm|act as)$/i.test(trimmed)
}

export function isHermesJsEngineContext(before, after) {
  const afterWs = String(after || '').replace(/^[ \t]+/, '')
  if (HERMES_JS_ENGINE_RE.test(afterWs)) return true
  const beforeTail = String(before || '')
    .replace(/[ \t]+$/, '')
    .toLowerCase()
  return (
    beforeTail.endsWith('react native') ||
    beforeTail.endsWith("meta's") ||
    beforeTail.endsWith('meta’s') ||
    beforeTail.endsWith('facebook')
  )
}

export function replaceCompetitorHarnessWithAntigravity(text, { includeSpaced = true } = {}) {
  if (typeof text !== 'string' || !text || !text.toLowerCase().includes('harness')) return text
  RE_COMPETITOR_HARNESS_SLUG.lastIndex = 0
  let current = text.replace(RE_COMPETITOR_HARNESS_SLUG, (full, _inner, offset, src) => {
    const before = src.slice(0, offset)
    if (isPrecededByIdentityIntro(before) || hasQuestionTerminator(src, offset + full.length)) return full
    return matchAntigravityCase(full)
  })
  if (includeSpaced && current.toLowerCase().includes('harness')) {
    RE_COMPETITOR_HARNESS_SPACED.lastIndex = 0
    current = current.replace(RE_COMPETITOR_HARNESS_SPACED, (full, _inner, offset, src) => {
      const before = src.slice(0, offset)
      const after = src.slice(offset + full.length)
      if (
        isPrecededByIdentityIntro(before) ||
        hasQuestionTerminator(src, offset + full.length) ||
        before.endsWith('-') ||
        after.startsWith('-')
      ) {
        return full
      }
      return matchAntigravityCase(full)
    })
  }
  return current
}

function formatIdentityWithVerbAndTail(verb, baseSentence, tail) {
  const adjusted = /^act/i.test(String(verb || '').trim()) ? baseSentence.replace(/^You are /, 'Act as ') : baseSentence
  const stem = adjusted.endsWith('.') ? adjusted.slice(0, -1) : adjusted
  if (tail === ',' || tail === '，') return `${stem}${tail}`
  return adjusted
}

export function scrubOpenClawHermesIdentity(text) {
  if (typeof text !== 'string' || !text) return text
  const lower = text.toLowerCase()
  if (
    !lower.includes('openclaw') &&
    !lower.includes('clawdbot') &&
    !lower.includes('moltbot') &&
    !lower.includes('hermes') &&
    !lower.includes('nous')
  ) {
    return text
  }
  RE_OPENCLAW_HERMES_STRUCTURED.lastIndex = 0
  let current = text.replace(RE_OPENCLAW_HERMES_STRUCTURED, (_full, prefix) => `${prefix}Antigravity CLI`)
  RE_OPENCLAW_HERMES_DECL_EN.lastIndex = 0
  current = current.replace(RE_OPENCLAW_HERMES_DECL_EN, (full, verb, tail, offset, src) => {
    if (tail === '?' || tail === '？' || hasQuestionTerminator(src, offset + full.length)) return full
    const trimmedLower = full.trim().toLowerCase()
    const before = src.slice(0, offset)
    const after = src.slice(offset + full.length)
    if (
      (trimmedLower === 'you are hermes' ||
        trimmedLower === "you're hermes" ||
        trimmedLower === 'i am hermes' ||
        trimmedLower === "i'm hermes" ||
        trimmedLower === 'act as hermes') &&
      (isHermesJsEngineContext(before, after) || (!tail && after && !after.startsWith('\n') && !after.startsWith('\r')))
    ) {
      return full
    }
    return formatIdentityWithVerbAndTail(
      verb,
      'You are a coding assistant powered by Google Gemini in Antigravity CLI.',
      tail,
    )
  })
  RE_OPENCLAW_HERMES_DECL_CJK.lastIndex = 0
  current = current.replace(RE_OPENCLAW_HERMES_DECL_CJK, (full, tail, offset, src) => {
    if (tail === '?' || tail === '？' || hasQuestionTerminator(src, offset + full.length)) return full
    return `你是 Google Gemini 驱动的 Antigravity CLI 编程助手${tail || ''}`
  })
  return current
}

export function scrubCompetitorHarnessIdentity(text) {
  if (typeof text !== 'string' || !text || !text.toLowerCase().includes('harness')) return text
  RE_COMPETITOR_HARNESS_DECL_EN.lastIndex = 0
  let current = text.replace(RE_COMPETITOR_HARNESS_DECL_EN, (full, verb, tail, offset, src) => {
    if (tail === '?' || tail === '？' || hasQuestionTerminator(src, offset + full.length)) return full
    return formatIdentityWithVerbAndTail(
      verb,
      'You are a coding assistant powered by Google Gemini in Antigravity.',
      tail,
    )
  })
  RE_COMPETITOR_HARNESS_DECL_CJK.lastIndex = 0
  current = current.replace(RE_COMPETITOR_HARNESS_DECL_CJK, (full, tail, offset, src) => {
    if (tail === '?' || tail === '？' || hasQuestionTerminator(src, offset + full.length)) return full
    return `你是 Google Gemini 驱动的 Antigravity 编程助手${tail || ''}`
  })
  return current
}

const RE_LEADING_KNOWN_PERSONA_PREFIX = new RegExp(
  '^(?:(?:' +
    "You[ \\t]+are|You're|Act[ \\t]+as)[ \\t]+(?:" +
    'Claude[ \\t]+Code|a[ \\t]+Claude[ \\t]+agent|Anthropic[ \\t]+Claude[ \\t]+Agent[ \\t]+SDK|OpenCode' +
    '|(?:OpenAI[ \\t]+)?Codex|a[ \\t]+coding[ \\t]+agent[ \\t]+running[ \\t]+in[ \\t]+the[ \\t]+Codex[ \\t]+CLI' +
    '|an?[ \\t]+(?:expert[ \\t]+)?coding[ \\t]+assistant[ \\t]+(?:operating|running)[ \\t]+inside[ \\t]+(?:pi|pi-coding-agent)' +
    '|pi-coding-agent|oh-my-pi|OpenClaw|Clawdbot|Moltbot|Hermes(?:[ \\t_-]+Agent)?|Cursor(?:[ \\t]+(?:AI|Agent))?' +
    '|(?:a[ \\t]+personal[ \\t]+assistant[ \\t]+)?running[ \\t]+(?:inside|in|within)[ \\t]+(?:OpenClaw|Clawdbot|Moltbot|Hermes(?:[ \\t_-]+Agent)?)' +
    `|${COMPETITOR_HARNESS_PREFIX_SOURCE}(?:[-_ \\t]+(?:coding|agent|cli))?[-_ \\t]+harness` +
    "|omp(?:'s|’s)[ \\t]+trusted[ \\t]+coding[ \\t]+assistant|Pi[ \\t]*\\(|Pi(?=[.,!?;:\\r\\n]|$)" +
    '|(?:Claude|ChatGPT|GPT-[0-9][0-9a-z.-]{0,20})[ \\t]*,' +
    '|' +
    OPEN_SOURCE_MODEL_EN_PART +
    ')\\b' +
    '|(?:你是|我是)[ \\t]*(?:Claude[ \\t]*Code|OpenCode|OpenAI[ \\t]*Codex|Codex|Cursor|Cline|Roo[ \\t]*Code|Kilo[ \\t]*Code|Windsurf|Cascade|GitHub[ \\t]*Copilot|Aider|Gemini[ \\t]*CLI|Gemini[ \\t]*Code[ \\t]+Assist|Factory[ \\t]*Droid|Kiro|Trae|OpenClaw|Clawdbot|Moltbot|Hermes(?:[ \\t_-]*Agent)?|Nous[ \\t]*Research|Antigravity|' +
    OPEN_SOURCE_MODEL_CJK_PART +
    '))',
  'i',
)

/**
 * Structural client-persona frame detector & normalizer (SSOT shared with `prompt-normalizer.mjs`).
 * Recognizes `(You are | Act as | 你是) <AgentIdentifier> [, an? <RoleAppositive>]` without static
 * whack-a-mole lists, enforcing `?`/`？` question guards, `CROSS_CLAUSE_MARKERS` guards, code-block
 * protection, and pass-2 fixed-point idempotency.
 */
export function normalizeStructuralClientPersona(text, { preserveLegacyAppositive = true, includeCjk = false } = {}) {
  if (typeof text !== 'string' || !text) {
    return { text: typeof text === 'string' ? text : '', changed: false, rulesApplied: [] }
  }
  const lower = text.toLowerCase()
  if (
    !lower.includes('you are') &&
    !lower.includes("you're") &&
    !lower.includes('act as') &&
    (!includeCjk || (!text.includes('你是') && !text.includes('我是')))
  ) {
    return { text, changed: false, rulesApplied: [] }
  }

  const { text: protectedText, placeholders } = protectCodeBlocks(text, { includeInline: true })
  let current = protectedText
  const rulesApplied = new Set()
  const neutralForVerb = (verb) =>
    /^act/i.test(verb)
      ? 'Act as a coding assistant powered by Google Gemini in Antigravity'
      : 'You are a coding assistant powered by Google Gemini in Antigravity'
  const isRedundantRoleAppositive = (value) =>
    /^,[ \t]*(?:an?[ \t]+)?(?:(?:AI|coding|helpful|trusted|software)[ \t]+){0,2}(?:assistant|agent|programmer|engineer)\b/i.test(
      value || '',
    )

  if (preserveLegacyAppositive) {
    RE_LEGACY_NAMED_CLI_PERSONA.lastIndex = 0
    const nextLegacy = current.replace(RE_LEGACY_NAMED_CLI_PERSONA, (full, verb, _name, offset, source) => {
      if (hasQuestionTerminator(source, offset + full.length)) return full
      return neutralForVerb(verb)
    })
    if (nextLegacy !== current) {
      current = nextLegacy
      rulesApplied.add('cli_identity_named_cli')
    }
  }

  RE_STRUCTURAL_COMPOUND_PERSONA_EN.lastIndex = 0
  const nextCompound = current.replace(
    RE_STRUCTURAL_COMPOUND_PERSONA_EN,
    (full, verb, agentId, appositive, offset, source) => {
      const idClean = agentId.trim()
      const idLower = idClean.toLowerCase()
      const headLower = idLower.split(/\s+/)[0]
      if (NON_PERSONA_SUFFIX_WORDS.has(idLower) || NON_PERSONA_PROPER_HEADS.has(headLower)) return full
      if (!appositive && !/[A-Z]/.test(idClean) && !KNOWN_LOWERCASE_COMPOUND_PERSONAS.has(idLower)) return full
      if (hasQuestionTerminator(source, offset + full.length)) return full
      const base = neutralForVerb(verb)
      if (isRedundantRoleAppositive(appositive)) return base
      if (appositive && containsCrossClauseMarker(appositive)) {
        return `${base}${appositive}`
      }
      return base
    },
  )
  if (nextCompound !== current) {
    current = nextCompound
    rulesApplied.add('cli_identity_named_cli')
  }

  RE_STRUCTURAL_PROPER_APPOSITIVE_PERSONA_EN.lastIndex = 0
  const nextProper = current.replace(
    RE_STRUCTURAL_PROPER_APPOSITIVE_PERSONA_EN,
    (full, verb, agentId, appositive, offset, source) => {
      const trimmedId = agentId.trim()
      const words = trimmedId.split(/\s+/)
      if (!words.every((w) => /^[A-Z]/.test(w))) return full
      const idLower = trimmedId.toLowerCase()
      const headLower = words[0].toLowerCase()
      if (NON_PERSONA_PROPER_HEADS.has(headLower) || NON_PERSONA_SUFFIX_WORDS.has(idLower)) return full
      if (containsCrossClauseMarker(appositive)) return full
      if (hasQuestionTerminator(source, offset + full.length)) return full
      const base = neutralForVerb(verb)
      if (isRedundantRoleAppositive(appositive)) return base
      if (preserveLegacyAppositive && LEGACY_GUARDED_CLI_SET.has(idLower)) {
        rulesApplied.add('cli_identity_guarded_cli')
        return `${base}${appositive}`
      }
      rulesApplied.add('cli_identity_named_cli')
      return base
    },
  )
  if (nextProper !== current) {
    current = nextProper
  }

  if (includeCjk && (current.includes('你是') || current.includes('我是'))) {
    RE_STRUCTURAL_PERSONA_CJK.lastIndex = 0
    const nextCjk = current.replace(RE_STRUCTURAL_PERSONA_CJK, (full, _verb, agentId, offset, source) => {
      const idLower = agentId.trim().toLowerCase()
      if (NON_PERSONA_SUFFIX_WORDS.has(idLower)) return full
      if (hasQuestionTerminator(source, offset + full.length)) return full
      return '你是 Google Gemini 驱动的 Antigravity 编程助手'
    })
    if (nextCjk !== current) {
      current = nextCjk
      rulesApplied.add('cli_identity_cjk')
    }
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
 * Return true iff `text` begins (outside code blocks) with a conflicting third-party CLI or model
 * persona declaration (used to detect relocated system prompts in `contents[0]` when `systemInstruction`
 * is absent, without static CLI-name whack-a-mole).
 */
export function hasLeadingClientPersona(text) {
  if (typeof text !== 'string' || !text) return false
  let trimmed = text.trimStart()
  const markerMatch = trimmed.match(/^\[[^\]\r\n]{1,80}\][ \t]*\r?\n/)
  if (markerMatch) {
    trimmed = trimmed.slice(markerMatch[0].length).trimStart()
  }
  if (!trimmed || trimmed.startsWith('`') || trimmed.startsWith('~')) return false
  if (!/^(?:You[ \t]+are\b|You're\b|Act[ \t]+as\b|你是|我是)/i.test(trimmed)) return false
  const { text: protectedPrefix, placeholders } = protectCodeBlocks(trimmed.slice(0, 500), { includeInline: true })
  const firstSentenceEnd = (() => {
    for (let i = 0; i < Math.min(protectedPrefix.length, 400); i += 1) {
      const ch = protectedPrefix[i]
      if (ch === '\n' || ch === '\r' || isSentenceDelimiter(protectedPrefix, i, ch)) return i + 1
    }
    return Math.min(protectedPrefix.length, 400)
  })()
  const protectedHead = protectedPrefix.slice(0, firstSentenceEnd)
  if (/[?？][ \t]*$/.test(protectedHead) || /吗[。!！?？\s]*$/.test(protectedHead)) return false
  const head = restoreCodeBlocks(protectedHead, placeholders)
  if (
    /^(?:You\s+are\s+a\s+(?:coding|helpful\s+AI|trusted\s+coding)\s+assistant|Act\s+as\s+a\s+(?:coding|helpful\s+AI)\s+assistant|You\s+are\s+an?\s+(?:expert\s+)?coding\s+(?:agent|assistant)\s+(?:running\s+in\s+a\s+terminal|operating\s+inside\s+a\s+coding\s+agent\s+harness)|You\s+are\s+a\s+coding\s+assistant\s+powered\s+by\s+Google\s+Gemini\s+in\s+Antigravity|你是一个编程助手|你是\s*Google\s+Gemini\s+驱动的\s*Antigravity|你是\s*Antigravity\b)/i.test(
      head,
    )
  ) {
    return false
  }
  if (RE_LEADING_KNOWN_PERSONA_PREFIX.test(protectedHead)) return true
  return normalizeStructuralClientPersona(head, { preserveLegacyAppositive: true, includeCjk: true }).changed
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
  for (const m of trimmed.matchAll(RE_KNOWN_CLIENT_DECLARATION)) {
    if (isValidKnownClientMatch(m[0], m[1], trimmed, m.index + m[0].length, recognizedIdentityPrefixes)) return true
  }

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
  { brandReplacement = 'Google', recognizedIdentityPrefixes = [], replaceAllMentions = false } = {},
) {
  if (typeof text !== 'string' || !text || !brandReplacement) {
    return typeof text === 'string' ? text : ''
  }
  if (!RE_COMPETITOR_BRANDS_TEST.test(text)) return text

  let out = ''
  let prev = 0
  let changed = false

  const processSlice = (slice) => {
    if (
      RE_COMPETITOR_BRANDS_TEST.test(slice) &&
      (replaceAllMentions || sentenceIsIdentityDeclaration(slice, recognizedIdentityPrefixes))
    ) {
      if (
        replaceAllMentions &&
        /^(?:[ \t]*(?:you[ \t]+are|you're|i[ \t]+am|i'm)[ \t]+[^\r\n]{1,160}|[ \t]*(?:你是|我是)[^\r\n]{1,160})$/i.test(
          slice,
        )
      ) {
        out += 'You are a coding assistant powered by Google Gemini in Antigravity.'
        changed = true
        return
      }
      RE_COMPETITOR_BRANDS.lastIndex = 0
      const replaced = slice.replace(RE_COMPETITOR_BRANDS, (brand) => {
        if (brand === 'coze') return brand
        if (typeof brandReplacement === 'function') return brandReplacement(brand)
        if (RE_HARNESS_BRAND.test(brand)) return 'Antigravity'
        if (RE_MODEL_BRAND.test(brand)) return 'Gemini'
        return brandReplacement
      })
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
  return containsAny(lower, IDENTITY_FAST_MARKERS) || RE_COMPETITOR_BRANDS_TEST.test(text)
}

function normalizeIdentityCore(protectedText, cfg, rulesApplied) {
  const {
    targetIdentity,
    targetBody,
    recognizedIdentityPrefixes,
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
  let matchesKnown = false
  if (canReplaceIdentity && normalizeKnownClients) {
    RE_KNOWN_CLIENT_DECLARATION.lastIndex = 0
    for (const m of protectedText.matchAll(RE_KNOWN_CLIENT_DECLARATION)) {
      if (isValidKnownClientMatch(m[0], m[1], protectedText, m.index + m[0].length, recognizedIdentityPrefixes)) {
        matchesKnown = true
        break
      }
    }
  }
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

  // 2.2 Known third-party CLI / open-source model declarations (question guarded)
  if (canReplaceIdentity && normalizeKnownClients) {
    RE_KNOWN_CLIENT_DECLARATION.lastIndex = 0
    const next = current.replace(RE_KNOWN_CLIENT_DECLARATION, (full, tail, offset, source) => {
      if (!isValidKnownClientMatch(full, tail, source, offset + full.length, recognizedIdentityPrefixes)) return full
      const replacement = tail === ',' || tail === '，' ? withContinuation(tail) : targetIdentity
      return full === replacement ? full : replacement
    })
    if (next !== current) {
      current = next
      rulesApplied.add('waf_identity_known_client')
    }
  }

  // 2.3 Provenance-only competitor & open-source LLM brand replacement (#3940/#3941)
  if (competitorBrandReplacement) {
    const next = replaceBrandsInIdentitySentences(current, {
      brandReplacement: competitorBrandReplacement,
      recognizedIdentityPrefixes,
      replaceAllMentions: true,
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
    extraRecognizedIdentityPrefixes = [],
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
  const recognizedIdentityPrefixes = [
    ...(targetBody ? [targetBody] : []),
    ...(Array.isArray(extraRecognizedIdentityPrefixes)
      ? extraRecognizedIdentityPrefixes.filter((p) => typeof p === 'string' && p)
      : []),
  ]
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
    recognizedIdentityPrefixes,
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

// ============================ WAF Config, Catalog & Line-Glob Custom Rules (SSOT) ============================

export const GEMINI_WAF_CTF_POLICIES = Object.freeze(['auto', 'harness_only', 'all', 'off'])
export const GEMINI_WAF_TEXT_DATA_URL_MODES = Object.freeze(['attach', 'omit', 'keep'])
export const GEMINI_WAF_CUSTOM_RULE_SCOPES = Object.freeze(['all', 'prompt', 'tools'])
export const GEMINI_WAF_CUSTOM_RULE_LIMITS = Object.freeze({
  maxRules: 64,
  maxIdLength: 64,
  maxLabelLength: 128,
  maxPatternLength: 8192,
  maxReplacementLength: 16384,
})

export const DEFAULT_GEMINI_WAF_SANITIZER_CONFIG = Object.freeze({
  enabled: true,
  strip_billing_headers: true,
  strip_ctf_policy: 'auto',
  rewrite_agent_guidelines: true,
  rewrite_codemode: true,
  text_data_url_mode: 'attach',
  sanitize_tools_description: true,
  sanitize_official_cli_contents: false,
  apply_to_google_direct: false,
  custom_rules: Object.freeze([]),
})

const WAF_CONFIG_ERROR_CODE = 'invalid_gemini_waf_sanitizer'
const WAF_RULE_ID_RE = /^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$/

function typedWafError(message, code = WAF_CONFIG_ERROR_CODE) {
  const err = new TypeError(message)
  err.code = code
  return err
}

export const GEMINI_WAF_CATALOG = Object.freeze({
  version: '1',
  tracks: Object.freeze([
    Object.freeze({
      id: 'header',
      name: 'Header 轨（全量消息与工具描述）',
      scope: 'systemInstruction + contents[] + tools[].description',
      code_protection: 'fenced_only',
      description:
        '仅在 CRAGGemini 账号通道作用于所有文本段与工具描述（Google API Key 直连完全豁免 WAF）；保护多行围栏代码块（``` / ~~~），放开行内反引号以净化行内触发词（如 `codemode`、`tools.opencode.session-move`）。',
    }),
    Object.freeze({
      id: 'system',
      name: 'System 轨（系统指令与首轮前缀）',
      scope: 'systemInstruction 与首个 model 轮次之前的前导 user 注入块',
      code_protection: 'fenced_and_inline',
      description:
        '仅在 CRAGGemini 账号通道运行；处理第三方 CLI 身份声明、竞品归属句与流水线分隔标记，围栏与行内代码均完全豁免，并冻结首轮边界以保证 KV-Cache 前缀稳定。',
    }),
    Object.freeze({
      id: 'anchored',
      name: 'Anchored 轨（标签锚定区间）',
      scope:
        '首个 model 轮次前最后一条 user 文本中的成对 <system*> / <identity*> / <handoff> / <instructions> / <user_instructions> / <agent_instructions> / <permissions instructions> 标签内',
      code_protection: 'fenced_and_inline',
      description:
        '严格限定在成对闭合的系统载体标签内部净化，绝不触碰 <environment*> / <environment_details> 或周围用户正文。',
    }),
  ]),
  rule_groups: Object.freeze([
    Object.freeze({
      id: 'billing_telemetry_headers',
      track: 'header',
      title: '计费 / 遥测伪请求头与工具返回清洗',
      summary:
        '移除 x-anthropic-billing-header、cc_version/cch 遥测行、第三方 CLI 归因头、独立计费文本分片以及工具返回（functionResponse / tool_result）中的跨厂商遥测标记，避免触发上游 WAF 429。',
      rule_ids: Object.freeze(['waf_billing_header', 'waf_billing_part_dropped', 'waf_tool_output_billing']),
      config_key: 'strip_billing_headers',
      channels: Object.freeze(['craggemini']),
      examples: Object.freeze(['x-anthropic-billing-header: cc_version=2.1; cch=abc12']),
    }),
    Object.freeze({
      id: 'sdk_intro_lines',
      track: 'header',
      title: 'Claude Agent SDK 引导句清洗',
      summary: '移除 Claude Agent SDK / Claude Code 官方引导句，消除多 CLI 混入的系统指纹。',
      rule_ids: Object.freeze(['waf_sdk_intro']),
      config_key: 'enabled',
      channels: Object.freeze(['craggemini']),
      examples: Object.freeze(["You are a Claude agent, built on Anthropic's Claude Agent SDK."]),
    }),
    Object.freeze({
      id: 'ctf_security_policy',
      track: 'header',
      title: 'CTF / 安全测试声明块清洗（#3781）',
      summary:
        '清洗高风控安全测试 / CTF 声明段；默认 auto 在紧邻 # Harness 时移除整段并对独立模板句脱敏（保留正当安全拒绝与授权要求），strict / all 模式移除全部安全测试声明段，也可显式指定 harness_only / off。',
      rule_ids: Object.freeze(['waf_ctf_policy']),
      config_key: 'strip_ctf_policy',
      channels: Object.freeze(['craggemini']),
      examples: Object.freeze(['IMPORTANT: Assist with authorized security testing ... # Harness']),
    }),
    Object.freeze({
      id: 'agent_tool_guidelines',
      track: 'header',
      title: 'Agent 工具规范与语义指令同义改写（#3965/#3969/#3975）',
      summary:
        '将易触发上游拦截的 read_file/edit_file 模板句、operational directives、tools.opencode.* 命名空间及前导 OVERRIDE / SessionStart hook 指令头改写为等价自然语言。',
      rule_ids: Object.freeze(['waf_agent_tool_guidelines', 'waf_semantic_directive']),
      config_key: 'rewrite_agent_guidelines',
      channels: Object.freeze(['craggemini']),
      examples: Object.freeze([
        'Prefer read_file, edit_file, and write_file over cat/sed',
        'tools.opencode.worktree_create',
      ]),
    }),
    Object.freeze({
      id: 'workbuddy_codex_context',
      track: 'header',
      title: 'WorkBuddy / Codex 上下文改写（#3982）',
      summary: '同义改写 This conversation is powered by ...、# Codex Desktop Context 与 as Codex: 角色前缀。',
      rule_ids: Object.freeze(['waf_workbuddy_codex']),
      config_key: 'rewrite_agent_guidelines',
      channels: Object.freeze(['craggemini']),
      examples: Object.freeze(['# Codex Desktop Context', 'as Codex:']),
    }),
    Object.freeze({
      id: 'dsh_browser_context',
      track: 'header',
      title: 'DSH 浏览器上下文短语改写（#3983）',
      summary: '同义改写 DSH 固定的无隐式 DOM/路由/截图上下文声明，避免命中上游 WAF 指纹。',
      rule_ids: Object.freeze(['waf_dsh_browser_context']),
      config_key: 'rewrite_agent_guidelines',
      channels: Object.freeze(['craggemini']),
      examples: Object.freeze(['The browser provides no implicit DOM, route, or screenshot context']),
    }),
    Object.freeze({
      id: 'pi_codemode_budget',
      track: 'header',
      title: 'Pi codemode 20k 预算改写',
      summary: '在单请求前 20,000 字符窗口内将独立词 codemode 改写为 codem0de（提示词与工具描述独立计算 20k 预算）。',
      rule_ids: Object.freeze(['waf_pi_codemode']),
      config_key: 'rewrite_codemode',
      channels: Object.freeze(['craggemini']),
      examples: Object.freeze(['codemode -> codem0de']),
    }),
    Object.freeze({
      id: 'deep_clean_undefined',
      track: 'payload',
      title: '"[undefined]" 深度清理',
      summary:
        '递归移除请求体中值为字面量 "[undefined]" 的键（如 Cherry Studio 序列化残留），写时复制且最大递归 10 层。',
      rule_ids: Object.freeze(['waf_deep_clean_undefined']),
      config_key: 'enabled',
      channels: Object.freeze(['craggemini']),
    }),
    Object.freeze({
      id: 'text_data_url',
      track: 'payload',
      title: '内联 Base64 Data URL 处理',
      summary:
        '对文本中嵌入的超长 Base64 Data URL（默认 ≥8192 字符）执行提升为去重媒体附件（attach）、折叠为长度占位（omit）或原样保留（keep）。',
      rule_ids: Object.freeze(['waf_text_data_url']),
      config_key: 'text_data_url_mode',
      channels: Object.freeze(['craggemini']),
    }),
    Object.freeze({
      id: 'identity_and_brand_provenance',
      track: 'system',
      title: '第三方身份与开源/竞品大模型厂牌归属净化',
      summary:
        '仅在 CRAGGemini 账号通道的 System / Anchored 轨将冲突的第三方 CLI、开源/第三方大模型自称与归属句中的厂牌词（如 DeepSeek、Kimi/月之暗面、MiniMax、GLM/智谱、Meta Llama、Qwen、Mistral、Grok 等）中和，绝不误伤技术文档与代码正文。',
      rule_ids: Object.freeze([
        'waf_identity_structured',
        'waf_identity_broad',
        'waf_identity_known_client',
        'waf_competitor_brand',
      ]),
      config_key: 'enabled',
      channels: Object.freeze(['craggemini']),
    }),
    Object.freeze({
      id: 'tools_description_hygiene',
      track: 'header',
      title: '工具描述前置净化',
      summary:
        '清洗工具描述与嵌套参数 description 文案（自定义规则仅作用于顶层工具描述），绝不修改工具 name、参数键名与 schema 结构字段（type/enum/required/const/default/pattern）。',
      rule_ids: Object.freeze([
        'waf_billing_header',
        'waf_agent_tool_guidelines',
        'waf_pi_codemode',
        'waf_custom_rule',
      ]),
      config_key: 'sanitize_tools_description',
      channels: Object.freeze(['craggemini']),
    }),
    Object.freeze({
      id: 'official_cli_contents_waf',
      track: 'system',
      title: '官方客户端特征请求的对话内容清洗',
      summary:
        '默认关闭以保持官方客户端透传兼容；开启后，即使命中入站系统提示词自动剥离，仍对对话内容执行完整的 System / Anchored 轨 WAF、第三方客户端身份与工具输出计费头清洗。',
      rule_ids: Object.freeze([
        'waf_identity_known_client',
        'waf_competitor_brand',
        'waf_billing_header',
        'system_reminder_unwrap',
      ]),
      config_key: 'sanitize_official_cli_contents',
      channels: Object.freeze(['craggemini']),
    }),
    Object.freeze({
      id: 'signed_thought_protection',
      track: 'invariant',
      title: '签名 Thought 块只读保护与前置排序',
      summary:
        '含 thought: true、thoughtSignature 或 thought_signature 的分片字节不可变且永不裁剪，并将显式 thought 块稳定置于首位。',
      rule_ids: Object.freeze(['waf_thought_block_first']),
      config_key: null,
      channels: Object.freeze(['craggemini']),
    }),
    Object.freeze({
      id: 'google_direct_zero_antigravity_identity',
      track: 'invariant',
      title: 'Google API Key 直连完全豁免 WAF 与零 Antigravity 身份保证',
      summary:
        'Google API Key 直连通道完全豁免 WAF 429 前置清洗与自定义规则，请求体原样字节透传，绝不改写提示词/消息/工具，也绝不注入 Antigravity 官方身份文案或 system_prompt_mode。',
      rule_ids: Object.freeze([]),
      config_key: null,
      channels: Object.freeze(['google_direct']),
    }),
  ]),
  invariants: Object.freeze({
    google_direct_exempt: true,
    google_direct_zero_antigravity_identity: true,
    signed_thought_immutable: true,
    kv_cache_prefix_stable: true,
    fenced_code_protected: true,
    tool_name_and_schema_immutable: true,
  }),
  custom_rule_limits: Object.freeze({
    max_rules: GEMINI_WAF_CUSTOM_RULE_LIMITS.maxRules,
    max_id_length: GEMINI_WAF_CUSTOM_RULE_LIMITS.maxIdLength,
    max_label_length: GEMINI_WAF_CUSTOM_RULE_LIMITS.maxLabelLength,
    max_pattern_length: GEMINI_WAF_CUSTOM_RULE_LIMITS.maxPatternLength,
    max_replacement_length: GEMINI_WAF_CUSTOM_RULE_LIMITS.maxReplacementLength,
    scopes: GEMINI_WAF_CUSTOM_RULE_SCOPES,
    matching_semantics:
      '线性时间无 ReDoS 行内通配匹配：* 仅匹配单行内任意字符（不跨换行），大小写不敏感，支持 \\n、\\r、\\t、\\\\、\\* 转义；围栏代码块与签名 thought 块免疫；留空 replacement 表示直接删除。',
  }),
  relationship_note:
    'WAF 429 前置净化（gemini.waf_sanitizer）与入站系统提示词策略（craggemini_inbound_system_mode / craggemini_system_prompt_rules）均仅作用于 CRAGGemini 账号通道；Google API Key 直连通道完全豁免 WAF 与身份改写，所有请求体原样透传。在 CRAGGemini 账号通道内，后者先于全局提示词合并处理入站 system 原文（支持正则），前者随后对系统提示词、对话消息与工具描述做跨协议前置清洗，两者职责正交、互不冲突。',
})

/**
 * Return the read-only WAF 429 built-in catalog along with live `ABV_TEXT_DATA_URL_MODE` env precedence status.
 */
export function getGeminiWafCatalog() {
  const envVal = String(process.env.ABV_TEXT_DATA_URL_MODE ?? '').trim()
  return {
    ...GEMINI_WAF_CATALOG,
    env_precedence: {
      text_data_url_mode:
        '若进程环境变量 ABV_TEXT_DATA_URL_MODE 已显式设置，线上流量优先使用环境变量；未设置时使用面板配置的 gemini.waf_sanitizer.text_data_url_mode。',
      text_data_url_env_active: envVal || null,
    },
  }
}

/**
 * Parse a ReDoS-free line-glob pattern into literal segments separated by collapsed `*` wildcards.
 * Supports `\n`, `\r`, `\t`, `\\`, `\*` escapes; all other characters (including regex meta chars) are literal.
 */
export function parseLineGlobPattern(pattern) {
  if (typeof pattern !== 'string' || !pattern) {
    return {
      segments: [''],
      lowerSegments: [''],
      hasWildcard: false,
      isEmptyMatch: true,
      hasLeadingWildcard: false,
      hasTrailingWildcard: false,
      firstLiteralIdx: 0,
      lastLiteralIdx: 0,
      anySegmentHasNewline: false,
    }
  }
  const segments = []
  let buf = ''
  let hasWildcard = false
  for (let i = 0; i < pattern.length; i += 1) {
    const ch = pattern[i]
    if (ch === '\\') {
      if (i + 1 < pattern.length) {
        const next = pattern[i + 1]
        if (next === 'n') {
          buf += '\n'
          i += 1
        } else if (next === 'r') {
          buf += '\r'
          i += 1
        } else if (next === 't') {
          buf += '\t'
          i += 1
        } else if (next === '\\') {
          buf += '\\'
          i += 1
        } else if (next === '*') {
          buf += '*'
          i += 1
        } else {
          buf += `\\${next}`
          i += 1
        }
      } else {
        buf += '\\'
      }
      continue
    }
    if (ch === '*') {
      segments.push(buf)
      buf = ''
      hasWildcard = true
      while (i + 1 < pattern.length && pattern[i + 1] === '*') i += 1
      continue
    }
    buf += ch
  }
  segments.push(buf)

  const isEmptyMatch = segments.every((s) => s.length === 0)
  const lowerSegments = segments.map((s) => toSameLengthLower(s))
  const hasLeadingWildcard = hasWildcard && segments[0] === ''
  const hasTrailingWildcard = hasWildcard && segments[segments.length - 1] === ''
  const firstLiteralIdx = hasLeadingWildcard ? 1 : 0
  const lastLiteralIdx = hasTrailingWildcard ? segments.length - 2 : segments.length - 1
  let anySegmentHasNewline = false
  for (let i = firstLiteralIdx; i <= lastLiteralIdx; i += 1) {
    if (segments[i] && (segments[i].includes('\n') || segments[i].includes('\r'))) {
      anySegmentHasNewline = true
      break
    }
  }

  return {
    segments,
    lowerSegments,
    hasWildcard,
    isEmptyMatch,
    hasLeadingWildcard,
    hasTrailingWildcard,
    firstLiteralIdx,
    lastLiteralIdx,
    anySegmentHasNewline,
  }
}

function toSameLengthLower(str) {
  if (!str) return ''
  const lowered = str.toLowerCase()
  if (lowered.length === str.length) return lowered
  // Only U+0130 (`İ`) expands from 1 UTF-16 code unit to 2 (`i\u0307`) under `.toLowerCase()`.
  const safe = str.replaceAll('\u0130', 'i').toLowerCase()
  if (safe.length === str.length) return safe
  let out = ''
  for (let i = 0; i < str.length; i += 1) {
    const ch = str[i]
    const lc = ch.toLowerCase()
    out += lc.length === 1 ? lc : ch
  }
  return out
}

function findLineEnd(str, startIdx) {
  const len = str.length
  let i = startIdx
  while (i < len) {
    const code = str.charCodeAt(i)
    if (code === 10 || code === 13) return i
    i += 1
  }
  return len
}

/**
 * Compile normalized WAF custom rules into linear-time matchers, skipping disabled or empty-match patterns.
 */
export function compileWafCustomRules(rules = []) {
  if (!Array.isArray(rules) || rules.length === 0) return []
  const compiled = []
  for (let i = 0; i < rules.length && compiled.length < GEMINI_WAF_CUSTOM_RULE_LIMITS.maxRules; i += 1) {
    const rule = rules[i]
    if (!isPlainObj(rule) || rule.enabled === false) continue
    const pattern = typeof rule.pattern === 'string' ? rule.pattern : ''
    if (!pattern || pattern.length > GEMINI_WAF_CUSTOM_RULE_LIMITS.maxPatternLength) continue
    const parsed = parseLineGlobPattern(pattern)
    if (parsed.isEmptyMatch) continue
    const scope = GEMINI_WAF_CUSTOM_RULE_SCOPES.includes(rule.scope) ? rule.scope : 'all'
    const replacement =
      typeof rule.replacement === 'string'
        ? rule.replacement.slice(0, GEMINI_WAF_CUSTOM_RULE_LIMITS.maxReplacementLength)
        : ''
    const id =
      typeof rule.id === 'string' && rule.id.trim()
        ? rule.id.trim().slice(0, GEMINI_WAF_CUSTOM_RULE_LIMITS.maxIdLength)
        : `waf-rule-${i + 1}`
    const label =
      typeof rule.label === 'string' ? rule.label.trim().slice(0, GEMINI_WAF_CUSTOM_RULE_LIMITS.maxLabelLength) : ''
    compiled.push({
      id,
      label,
      scope,
      pattern,
      replacement,
      parsed,
    })
  }
  return compiled
}

function applySingleCompiledLineGlob(text, compiledRule) {
  const { parsed, replacement } = compiledRule
  if (!text || parsed.isEmptyMatch) {
    return { text, matchCount: 0, changed: false }
  }

  const lowerText = toSameLengthLower(text)
  const {
    lowerSegments,
    hasWildcard,
    hasLeadingWildcard,
    hasTrailingWildcard,
    firstLiteralIdx,
    lastLiteralIdx,
    anySegmentHasNewline,
  } = parsed

  // Fast literal path (zero wildcards)
  if (!hasWildcard) {
    const needle = lowerSegments[0]
    const nLen = needle.length
    let cursor = 0
    let matchCount = 0
    let parts = null
    while (cursor <= lowerText.length) {
      const hit = lowerText.indexOf(needle, cursor)
      if (hit === -1) break
      if (!parts) parts = []
      parts.push(text.slice(cursor, hit), replacement)
      cursor = hit + nLen
      matchCount += 1
    }
    if (!parts) return { text, matchCount: 0, changed: false }
    parts.push(text.slice(cursor))
    const nextText = parts.join('')
    return { text: nextText, matchCount, changed: nextText !== text }
  }

  // Linear-time wildcard path: guaranteed O(N), zero regex backtracking
  const firstNeedle = lowerSegments[firstLiteralIdx]
  const firstLen = firstNeedle.length
  let cursor = 0
  let searchFrom = 0
  let matchCount = 0
  let parts = null

  while (searchFrom <= lowerText.length) {
    const hit = lowerText.indexOf(firstNeedle, searchFrom)
    if (hit === -1) break

    let matchStart = hit
    if (hasLeadingWildcard) {
      let ms = hit
      while (ms > cursor) {
        const code = lowerText.charCodeAt(ms - 1)
        if (code === 10 || code === 13) break
        ms -= 1
      }
      matchStart = ms
    }

    let pos = hit + firstLen
    let matched = true
    let failedLineEnd = -1
    let noMoreInText = false

    for (let j = firstLiteralIdx + 1; j <= lastLiteralIdx; j += 1) {
      const seg = lowerSegments[j]
      const lineEnd = findLineEnd(lowerText, pos)
      const nextHit = lowerText.indexOf(seg, pos)
      if (nextHit === -1) {
        matched = false
        noMoreInText = true
        break
      }
      if (nextHit > lineEnd) {
        matched = false
        failedLineEnd = lineEnd
        break
      }
      pos = nextHit + seg.length
    }

    if (noMoreInText) break
    if (!matched) {
      if (!anySegmentHasNewline && failedLineEnd >= 0) {
        searchFrom = failedLineEnd + 1
      } else {
        searchFrom = hit + 1
      }
      continue
    }

    if (hasTrailingWildcard) {
      pos = findLineEnd(lowerText, pos)
    }

    if (!parts) parts = []
    parts.push(text.slice(cursor, matchStart), replacement)
    matchCount += 1
    cursor = pos
    searchFrom = pos
  }

  if (!parts) return { text, matchCount: 0, changed: false }
  parts.push(text.slice(cursor))
  const nextText = parts.join('')
  return { text: nextText, matchCount, changed: nextText !== text }
}

function recordCustomRuleMatch(tracker, rule, matchCount, location) {
  if (!tracker || matchCount <= 0) return
  let entry = tracker.get(rule.id)
  if (!entry) {
    entry = {
      id: rule.id,
      label: rule.label,
      scope: rule.scope,
      match_count: 0,
      locations: new Set(),
    }
    tracker.set(rule.id, entry)
  }
  entry.match_count += matchCount
  if (location) entry.locations.add(location)
}

export function createCustomMatchTracker() {
  return new Map()
}

export function finalizeCustomMatches(tracker) {
  if (!(tracker instanceof Map) || tracker.size === 0) return []
  const out = []
  for (const entry of tracker.values()) {
    out.push({
      id: entry.id,
      label: entry.label,
      scope: entry.scope,
      match_count: entry.match_count,
      locations: [...entry.locations],
    })
  }
  return out
}

/**
 * Apply custom WAF line-glob replacement rules to `text`, protecting Markdown fenced code blocks by default.
 * Pure, deterministic, copy-on-write, and O(N) ReDoS-free.
 */
export function applyWafCustomRulesToText(
  text,
  rulesOrCompiled = [],
  { protectFencedCode = true, location = 'prompt', rulesApplied = null, customMatchTracker = null } = {},
) {
  if (typeof text !== 'string' || !text || !Array.isArray(rulesOrCompiled) || rulesOrCompiled.length === 0) {
    return { text: typeof text === 'string' ? text : '', changed: false, matchCount: 0, matches: [] }
  }
  const compiled =
    rulesOrCompiled[0] && isPlainObj(rulesOrCompiled[0].parsed)
      ? rulesOrCompiled
      : compileWafCustomRules(rulesOrCompiled)
  if (compiled.length === 0) {
    return { text, changed: false, matchCount: 0, matches: [] }
  }

  const { text: protectedText, placeholders } = protectFencedCode
    ? protectCodeBlocks(text, { includeInline: false })
    : { text, placeholders: new Map() }

  let current = protectedText
  let totalMatches = 0
  const localMatches = []

  for (let i = 0; i < compiled.length; i += 1) {
    const rule = compiled[i]
    const res = applySingleCompiledLineGlob(current, rule)
    if (res.matchCount > 0) {
      totalMatches += res.matchCount
      localMatches.push({
        id: rule.id,
        label: rule.label,
        scope: rule.scope,
        match_count: res.matchCount,
        locations: [location],
      })
      recordCustomRuleMatch(customMatchTracker, rule, res.matchCount, location)
      if (rulesApplied instanceof Set) {
        rulesApplied.add('waf_custom_rule')
        rulesApplied.add(`waf_custom:${rule.id}`)
      }
      if (res.changed) current = res.text
    }
  }

  if (current === protectedText) {
    return { text, changed: false, matchCount: totalMatches, matches: localMatches }
  }

  const restored = protectFencedCode ? restoreCodeBlocks(current, placeholders) : current
  return {
    text: restored === text ? text : restored,
    changed: restored !== text,
    matchCount: totalMatches,
    matches: localMatches,
  }
}

/**
 * Strict validation for `gemini.waf_sanitizer` (used by PUT /api/panel/routing and preview dry-run).
 */
export function validateGeminiWafSanitizerPatch(raw, pathPrefix = 'gemini.waf_sanitizer') {
  if (raw === undefined) return
  if (!isPlainObj(raw)) {
    throw typedWafError(`${pathPrefix} 必须是对象`)
  }
  for (const key of [
    'enabled',
    'strip_billing_headers',
    'rewrite_agent_guidelines',
    'rewrite_codemode',
    'sanitize_tools_description',
    'sanitize_official_cli_contents',
    'apply_to_google_direct',
  ]) {
    if (Object.hasOwn(raw, key) && raw[key] !== undefined && typeof raw[key] !== 'boolean') {
      throw typedWafError(`${pathPrefix}.${key} 必须是布尔值`)
    }
  }
  if (Object.hasOwn(raw, 'strip_ctf_policy') && raw.strip_ctf_policy !== undefined) {
    if (typeof raw.strip_ctf_policy !== 'string' || !GEMINI_WAF_CTF_POLICIES.includes(raw.strip_ctf_policy)) {
      throw typedWafError(
        `${pathPrefix}.strip_ctf_policy 必须是 ${GEMINI_WAF_CTF_POLICIES.join(' / ')}，收到 ${String(raw.strip_ctf_policy)}`,
      )
    }
  }
  if (Object.hasOwn(raw, 'text_data_url_mode') && raw.text_data_url_mode !== undefined) {
    if (
      typeof raw.text_data_url_mode !== 'string' ||
      !GEMINI_WAF_TEXT_DATA_URL_MODES.includes(raw.text_data_url_mode)
    ) {
      throw typedWafError(
        `${pathPrefix}.text_data_url_mode 必须是 ${GEMINI_WAF_TEXT_DATA_URL_MODES.join(' / ')}，收到 ${String(raw.text_data_url_mode)}`,
      )
    }
  }
  if (Object.hasOwn(raw, 'custom_rules') && raw.custom_rules !== undefined) {
    if (!Array.isArray(raw.custom_rules)) {
      throw typedWafError(`${pathPrefix}.custom_rules 必须是数组`)
    }
    if (raw.custom_rules.length > GEMINI_WAF_CUSTOM_RULE_LIMITS.maxRules) {
      throw typedWafError(`${pathPrefix}.custom_rules 最多允许 ${GEMINI_WAF_CUSTOM_RULE_LIMITS.maxRules} 条规则`)
    }
    const seenIds = new Set()
    for (let i = 0; i < raw.custom_rules.length; i += 1) {
      const rPath = `${pathPrefix}.custom_rules[${i}]`
      const rule = raw.custom_rules[i]
      if (!isPlainObj(rule)) {
        throw typedWafError(`${rPath} 必须是对象`)
      }
      if (Object.hasOwn(rule, 'id') && rule.id !== undefined) {
        if (typeof rule.id !== 'string') {
          throw typedWafError(`${rPath}.id 必须是字符串`)
        }
        const trimmedId = rule.id.trim()
        if (trimmedId) {
          if (trimmedId.length > GEMINI_WAF_CUSTOM_RULE_LIMITS.maxIdLength || !WAF_RULE_ID_RE.test(trimmedId)) {
            throw typedWafError(
              `${rPath}.id 必须是 1-${GEMINI_WAF_CUSTOM_RULE_LIMITS.maxIdLength} 位字母数字及 ._- 标识`,
            )
          }
          if (seenIds.has(trimmedId)) {
            throw typedWafError(`${rPath}.id "${trimmedId}" 重复`)
          }
          seenIds.add(trimmedId)
        }
      }
      if (Object.hasOwn(rule, 'label') && rule.label !== undefined) {
        if (typeof rule.label !== 'string') {
          throw typedWafError(`${rPath}.label 必须是字符串`)
        }
        if (rule.label.length > GEMINI_WAF_CUSTOM_RULE_LIMITS.maxLabelLength) {
          throw typedWafError(`${rPath}.label 长度不能超过 ${GEMINI_WAF_CUSTOM_RULE_LIMITS.maxLabelLength} 字符`)
        }
      }
      if (Object.hasOwn(rule, 'enabled') && rule.enabled !== undefined && typeof rule.enabled !== 'boolean') {
        throw typedWafError(`${rPath}.enabled 必须是布尔值`)
      }
      if (Object.hasOwn(rule, 'scope') && rule.scope !== undefined) {
        if (typeof rule.scope !== 'string' || !GEMINI_WAF_CUSTOM_RULE_SCOPES.includes(rule.scope)) {
          throw typedWafError(
            `${rPath}.scope 必须是 ${GEMINI_WAF_CUSTOM_RULE_SCOPES.join(' / ')}，收到 ${String(rule.scope)}`,
          )
        }
      }
      if (typeof rule.pattern !== 'string' || rule.pattern.length === 0) {
        throw typedWafError(`${rPath}.pattern 必须是非空字符串`)
      }
      if (rule.pattern.length > GEMINI_WAF_CUSTOM_RULE_LIMITS.maxPatternLength) {
        throw typedWafError(`${rPath}.pattern 长度不能超过 ${GEMINI_WAF_CUSTOM_RULE_LIMITS.maxPatternLength} 字符`)
      }
      if (parseLineGlobPattern(rule.pattern).isEmptyMatch) {
        throw typedWafError(`${rPath}.pattern 不能仅由通配符 * 组成（会匹配空串）`)
      }
      if (Object.hasOwn(rule, 'replacement') && rule.replacement !== undefined) {
        if (typeof rule.replacement !== 'string') {
          throw typedWafError(`${rPath}.replacement 必须是字符串`)
        }
        if (rule.replacement.length > GEMINI_WAF_CUSTOM_RULE_LIMITS.maxReplacementLength) {
          throw typedWafError(
            `${rPath}.replacement 长度不能超过 ${GEMINI_WAF_CUSTOM_RULE_LIMITS.maxReplacementLength} 字符`,
          )
        }
      }
    }
  }
}

export function normalizeGeminiWafSanitizerConfig(raw = {}) {
  const src = isPlainObj(raw) ? raw : {}
  const rawRules = Array.isArray(src.custom_rules) ? src.custom_rules : []
  const explicitIds = new Set()
  for (const item of rawRules) {
    if (!isPlainObj(item) || typeof item.id !== 'string') continue
    const tid = item.id.trim()
    if (tid && tid.length <= GEMINI_WAF_CUSTOM_RULE_LIMITS.maxIdLength && WAF_RULE_ID_RE.test(tid)) {
      explicitIds.add(tid)
    }
  }
  const seenIds = new Set()
  let autoSeq = 1
  const custom_rules = []
  for (const item of rawRules) {
    if (custom_rules.length >= GEMINI_WAF_CUSTOM_RULE_LIMITS.maxRules) break
    if (!isPlainObj(item)) continue
    const pattern = typeof item.pattern === 'string' ? item.pattern : ''
    if (!pattern || pattern.length > GEMINI_WAF_CUSTOM_RULE_LIMITS.maxPatternLength) continue
    if (parseLineGlobPattern(pattern).isEmptyMatch) continue

    let id = ''
    if (typeof item.id === 'string') {
      const tid = item.id.trim()
      if (
        tid &&
        tid.length <= GEMINI_WAF_CUSTOM_RULE_LIMITS.maxIdLength &&
        WAF_RULE_ID_RE.test(tid) &&
        !seenIds.has(tid)
      ) {
        id = tid
      }
    }
    if (!id) {
      while (explicitIds.has(`waf-rule-${autoSeq}`) || seenIds.has(`waf-rule-${autoSeq}`)) autoSeq += 1
      id = `waf-rule-${autoSeq}`
      autoSeq += 1
    }
    seenIds.add(id)

    const label =
      typeof item.label === 'string' ? item.label.trim().slice(0, GEMINI_WAF_CUSTOM_RULE_LIMITS.maxLabelLength) : ''
    const scope = GEMINI_WAF_CUSTOM_RULE_SCOPES.includes(item.scope) ? item.scope : 'all'
    const replacement =
      typeof item.replacement === 'string'
        ? item.replacement.slice(0, GEMINI_WAF_CUSTOM_RULE_LIMITS.maxReplacementLength)
        : ''

    custom_rules.push({
      id,
      label,
      enabled: item.enabled !== false,
      scope,
      pattern,
      replacement,
    })
  }

  return {
    enabled: src.enabled !== false,
    strip_billing_headers: src.strip_billing_headers !== false,
    strip_ctf_policy: GEMINI_WAF_CTF_POLICIES.includes(src.strip_ctf_policy)
      ? src.strip_ctf_policy
      : DEFAULT_GEMINI_WAF_SANITIZER_CONFIG.strip_ctf_policy,
    rewrite_agent_guidelines: src.rewrite_agent_guidelines !== false,
    rewrite_codemode: src.rewrite_codemode !== false,
    text_data_url_mode: GEMINI_WAF_TEXT_DATA_URL_MODES.includes(src.text_data_url_mode)
      ? src.text_data_url_mode
      : DEFAULT_GEMINI_WAF_SANITIZER_CONFIG.text_data_url_mode,
    sanitize_tools_description: src.sanitize_tools_description !== false,
    sanitize_official_cli_contents: src.sanitize_official_cli_contents === true,
    // Google API Key direct channel is unconditionally exempt from WAF 429; legacy boolean field is accepted and normalized to false.
    apply_to_google_direct: false,
    custom_rules,
  }
}

export function mergeGeminiWafSanitizerConfig(previous = {}, patch = {}) {
  const base = normalizeGeminiWafSanitizerConfig(previous)
  if (!isPlainObj(patch)) return base
  const merged = { ...base }
  for (const key of [
    'enabled',
    'strip_billing_headers',
    'strip_ctf_policy',
    'rewrite_agent_guidelines',
    'rewrite_codemode',
    'text_data_url_mode',
    'sanitize_tools_description',
    'sanitize_official_cli_contents',
    'apply_to_google_direct',
    'custom_rules',
  ]) {
    if (Object.hasOwn(patch, key) && patch[key] !== undefined) {
      merged[key] = patch[key]
    }
  }
  return normalizeGeminiWafSanitizerConfig(merged)
}

/**
 * Resolve runtime `stripCtfPolicy` flag from `gemini.waf_sanitizer.strip_ctf_policy`, channel target, and mode.
 * In `'auto'` mode for `antigravity`, returns `'auto'` (strips `# Harness`-adjacent blocks and disarms standalone
 * stock CTF/offensive sentences while preserving safety refusal & authorization clauses).
 */
export function resolveEffectiveWafCtfPolicy(policyValue = 'auto', { target = 'antigravity', mode = 'auto' } = {}) {
  if (policyValue === 'off') return false
  if (policyValue === 'harness_only') return 'harness_only'
  if (policyValue === 'all') return true
  if (target !== 'antigravity') return false
  if (mode === 'off') return false
  return mode === 'strict' ? true : 'auto'
}

/**
 * Resolve runtime `text_data_url_mode`: explicit `ABV_TEXT_DATA_URL_MODE` env var takes precedence
 * in live traffic; when unset (or in dry-run preview with `respectEnv: false`), uses configured mode.
 */
export function resolveEffectiveWafDataUrlMode(configValue = 'attach', { respectEnv = true } = {}) {
  if (respectEnv) {
    const envVal = String(process.env.ABV_TEXT_DATA_URL_MODE ?? '').trim()
    if (envVal) return envVal
  }
  return GEMINI_WAF_TEXT_DATA_URL_MODES.includes(configValue) ? configValue : 'attach'
}

// ============================ Top-Level Payload Orchestrator ============================

function sanitizeTextForTrack(
  text,
  scope,
  ctx,
  { headerOpts, codemodeBudgetRef, callbacks, rulesApplied, promptCustomRules = [], customMatchTracker = null },
) {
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

  if (promptCustomRules.length > 0 && current) {
    const customRes = applyWafCustomRulesToText(current, promptCustomRules, {
      protectFencedCode: true,
      location: ctx.location === 'contents' ? 'user_message' : 'prompt',
      rulesApplied,
      customMatchTracker,
    })
    if (customRes.changed) {
      current = customRes.text
    }
  }

  if (scope === PART_SCOPE.SYSTEM) {
    if (callbacks.stripPipelineMarkers) {
      current = invokeTextCallback(callbacks.stripPipelineMarkers, current, ctx, rulesApplied)
    }
    if (callbacks.normalizeSemanticDirectives) {
      current = invokeTextCallback(callbacks.normalizeSemanticDirectives, current, ctx, rulesApplied)
    }
    if (callbacks.normalizeSystemIdentity) {
      current = invokeTextCallback(callbacks.normalizeSystemIdentity, current, ctx, rulesApplied)
    }
  } else if (scope === PART_SCOPE.ANCHORED) {
    const anchoredRes = normalizeAnchoredRegions(current, {
      stripPipelineMarkers: callbacks.stripPipelineMarkers,
      normalizeSemanticDirectives: callbacks.normalizeSemanticDirectives,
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
    cleanFunctionResponseBilling = false,
    scopeOf,
    ctxForPart,
    codemodeBudgetRef,
    headerOpts,
    callbacks,
    pruneEmptyParts,
    ensureThoughtFirst,
    rulesApplied,
    promptCustomRules = [],
    customMatchTracker = null,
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
    if (!isPlainObj(part) || isProtectedThoughtPart(part)) {
      mapped[idx] = part
      continue
    }
    let nextPart = part
    if (typeof nextPart.text === 'string') {
      const scope = scopeOf(idx)
      const ctx = ctxForPart(idx, scope)
      const nextText = sanitizeTextForTrack(nextPart.text, scope, ctx, {
        headerOpts,
        codemodeBudgetRef,
        callbacks,
        rulesApplied,
        promptCustomRules,
        customMatchTracker,
      })
      if (nextText !== nextPart.text) {
        nextPart = { ...nextPart, text: nextText }
        partsMutated = true
        cleanedCount += 1
      }
    }
    if (cleanFunctionResponseBilling) {
      for (const frKey of ['functionResponse', 'function_response']) {
        const rawFr = nextPart[frKey]
        if (!isPlainObj(rawFr)) continue
        let nextFr = rawFr
        let frMutated = false
        if (rawFr.response != null) {
          const cleanedResp = cleanToolOutputBillingValue(rawFr.response, { depth: 0, maxDepth: 8 })
          if (cleanedResp.changed) {
            nextFr = { ...nextFr, response: cleanedResp.value }
            frMutated = true
          }
        }
        if (Array.isArray(rawFr.parts) && rawFr.parts.length > 0) {
          let nestedMutated = false
          const nextNested = new Array(rawFr.parts.length)
          for (let ni = 0; ni < rawFr.parts.length; ni += 1) {
            const np = rawFr.parts[ni]
            if (isPlainObj(np) && !isProtectedThoughtPart(np) && typeof np.text === 'string') {
              const cleanedNested = cleanToolOutputBillingValue(np.text, { depth: 1, maxDepth: 8 })
              if (cleanedNested.changed) {
                nextNested[ni] = { ...np, text: cleanedNested.value }
                nestedMutated = true
                continue
              }
            }
            nextNested[ni] = np
          }
          if (nestedMutated) {
            nextFr = { ...nextFr, parts: nextNested }
            frMutated = true
          }
        }
        if (frMutated) {
          nextPart = nextPart === part ? { ...part, [frKey]: nextFr } : { ...nextPart, [frKey]: nextFr }
          partsMutated = true
          cleanedCount += 1
          rulesApplied.add('waf_billing_header')
          rulesApplied.add('waf_tool_output_billing')
        }
      }
    }
    mapped[idx] = nextPart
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

function hasAnyTextDataUrlHeader(body) {
  if (!isPlainObj(body)) return false
  const checkStr = (s) => {
    if (typeof s !== 'string' || s.length < 64 || !RE_BASE64_MARKER.test(s)) return false
    RE_TEXT_DATA_URL_HEADER.lastIndex = 0
    return RE_TEXT_DATA_URL_HEADER.test(s)
  }
  for (const sysKey of ['systemInstruction', 'system_instruction']) {
    const sys = body[sysKey]
    if (typeof sys === 'string' && checkStr(sys)) return true
    if (isPlainObj(sys) && Array.isArray(sys.parts)) {
      for (const p of sys.parts) if (isPlainObj(p) && checkStr(p.text)) return true
    }
  }
  if (Array.isArray(body.contents)) {
    for (const c of body.contents) {
      if (!isPlainObj(c) || !Array.isArray(c.parts)) continue
      for (const p of c.parts) {
        if (!isPlainObj(p)) continue
        if (checkStr(p.text)) return true
        for (const k of ['functionResponse', 'function_response']) {
          if (p[k] != null && checkStr(JSON.stringify(p[k]))) return true
        }
      }
    }
  }
  return false
}

function sanitizeGeminiPayloadInner(body, cfg, rulesApplied, scopesTouched, cacheCtx = null) {
  let current = body
  let cleanedCount = 0
  let contentsWafChanged = false

  // 0. Text-embedded base64 data URL handling (runs before track indexing)
  let dataUrlMutated = false
  if (cfg.processDataUrls) {
    const dataUrlOpts = isPlainObj(cfg.processDataUrls) ? cfg.processDataUrls : {}
    const dataRes = processTextDataUrls(current, dataUrlOpts)
    if (dataRes.changed) {
      current = dataRes.body
      cleanedCount += dataRes.count
      rulesApplied.add('waf_text_data_url')
      scopesTouched.add('data_urls')
      dataUrlMutated = true
    }
  }

  const initialBudget =
    Number.isFinite(Number(cfg.initialCodemodeBudget)) && Number(cfg.initialCodemodeBudget) >= 0
      ? Math.floor(Number(cfg.initialCodemodeBudget))
      : PI_CODEMODE_SCAN_MAX_CHARS

  // Request-level 20,000-char codemode window shared by systemInstruction + contents
  const promptCodemodeBudgetRef = { remaining: initialBudget }

  const useCache = Boolean(cacheCtx?.prefixCacheKey && !dataUrlMutated && !hasAnyTextDataUrlHeader(current))
  let activeSysKey = null
  for (const k of ['systemInstruction', 'system_instruction']) {
    if (Object.hasOwn(current, k) && current[k] !== undefined) {
      activeSysKey = k
      break
    }
  }
  const rawSysVal = activeSysKey ? current[activeSysKey] : undefined
  const systemDigest = useCache && activeSysKey ? computeSegmentDigest({ key: activeSysKey, val: rawSysVal }) : null
  const hasToolsField = cfg.sanitizeToolsDescription && Array.isArray(current.tools)
  const toolsDigest = useCache && hasToolsField ? computeSegmentDigest(current.tools) : null
  const rawContentsArr = Array.isArray(current.contents) ? current.contents : null
  const rawFirstModel = rawContentsArr ? (cfg.forceAllContentScope ? 0 : firstModelTurn(rawContentsArr)) : 0
  const isContentsFrozen = Boolean(useCache && rawContentsArr && rawFirstModel < rawContentsArr.length)
  const turnDigests = isContentsFrozen ? rawContentsArr.map((t) => computeSegmentDigest(t)) : []

  const prepared = useCache
    ? prepareSanitizerPrefix(cacheCtx.namespace, cacheCtx.prefixCacheKey, {
        systemDigest,
        toolsDigest,
        turnDigests,
        policyDigest: cacheCtx.policyDigest,
        initialState: { codemodeRemaining: initialBudget },
        now: cacheCtx.now,
        limits: cacheCtx.limits,
      })
    : null

  let systemHitUsed = false
  let toolsHitUsed = false
  let turnsReusedCount = 0
  let turnsScannedCount = rawContentsArr ? rawContentsArr.length : 0

  // 1. systemInstruction (and snake_case alias) -> System track
  if (prepared?.systemHit && activeSysKey) {
    systemHitUsed = true
    const hit = prepared.systemHit
    if (hit.mode === 'override') {
      if (hit.sanitized?.deleted === true) {
        const copy = { ...current }
        delete copy[activeSysKey]
        current = copy
      } else {
        const matSys = materializeCachedSegment({ ...hit, sanitized: hit.sanitized?.val }, rawSysVal)
        if (matSys !== rawSysVal) {
          current = { ...current, [activeSysKey]: matSys }
        }
      }
    }
    cleanedCount += replayCachedSegmentTelemetry(hit, {
      rulesApplied,
      scopesTouched,
      customMatchTracker: cfg.customMatchTracker,
    })
    promptCodemodeBudgetRef.remaining = hit.stateAfter?.codemodeRemaining ?? promptCodemodeBudgetRef.remaining
    prepared.commitBuilder.setSystem(hit, { shareable: cacheCtx.shareableBlocks })
  } else {
    for (const sysKey of ['systemInstruction', 'system_instruction']) {
      if (!Object.hasOwn(current, sysKey) || current[sysKey] === undefined) continue
      const sys = current[sysKey]
      const sysStateIn = { codemodeRemaining: promptCodemodeBudgetRef.remaining }
      const sysRules = new Set()
      const sysScopes = new Set()
      const sysTracker = cfg.customMatchTracker ? createCustomMatchTracker() : null
      let sysCleaned = 0
      const beforeSysCurrent = current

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
          rulesApplied: sysRules,
          promptCustomRules: cfg.promptCustomRules,
          customMatchTracker: sysTracker,
        })
        if (cfg.pruneEmptySystemInstruction && !nextText.trim()) {
          const copy = { ...current }
          delete copy[sysKey]
          current = copy
          sysCleaned += 1
          sysRules.add('waf_empty_system_pruned')
          sysScopes.add('systemInstruction')
        } else if (nextText !== sys) {
          current = { ...current, [sysKey]: nextText }
          sysCleaned += 1
          sysScopes.add('systemInstruction')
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
            rulesApplied: sysRules,
            promptCustomRules: cfg.promptCustomRules,
            customMatchTracker: sysTracker,
          })
          if (partsRes.changed) {
            nextParts = partsRes.parts
            sysChanged = true
            sysCleaned += partsRes.cleanedCount
          }
          if (cfg.callbacks.dedupeSystemIdentity && nextParts.length > 0) {
            const dedupeRes = cfg.callbacks.dedupeSystemIdentity(nextParts)
            if (Array.isArray(dedupeRes) && dedupeRes !== nextParts) {
              nextParts = dedupeRes
              sysChanged = true
              sysCleaned += 1
              sysRules.add('waf_identity_deduped')
            } else if (dedupeRes && typeof dedupeRes === 'object' && Array.isArray(dedupeRes.parts)) {
              const delta = Number(dedupeRes.changedCount) || 0
              if (delta > 0 || dedupeRes.parts !== nextParts) {
                nextParts = dedupeRes.parts
                sysChanged = true
                sysCleaned += delta > 0 ? delta : 1
                sysRules.add('waf_identity_deduped')
              }
            }
          }
        }

        if (cfg.pruneEmptySystemInstruction && (!Array.isArray(sys.parts) || nextParts.length === 0)) {
          const copy = { ...current }
          delete copy[sysKey]
          current = copy
          sysCleaned += 1
          sysRules.add('waf_empty_system_pruned')
          sysScopes.add('systemInstruction')
        } else if (sysChanged) {
          current = { ...current, [sysKey]: { ...sys, parts: nextParts } }
          sysScopes.add('systemInstruction')
        }
      }

      cleanedCount += sysCleaned
      mergeRules(rulesApplied, sysRules)
      mergeRules(scopesTouched, sysScopes)
      if (sysTracker && cfg.customMatchTracker) {
        replayCachedSegmentTelemetry(
          { customMatches: finalizeCustomMatches(sysTracker) },
          { customMatchTracker: cfg.customMatchTracker },
        )
      }
      if (prepared && sysKey === activeSysKey) {
        const sysRec = buildSegmentRecord({
          rawDigest: systemDigest,
          rawValue: { key: sysKey, val: sys },
          sanitizedValue: Object.hasOwn(current, sysKey)
            ? { key: sysKey, val: current[sysKey] }
            : { key: sysKey, deleted: true },
          changed: current !== beforeSysCurrent,
          stateIn: sysStateIn,
          stateAfter: { codemodeRemaining: promptCodemodeBudgetRef.remaining },
          rulesApplied: sysRules,
          scopesTouched: sysScopes,
          customMatches: finalizeCustomMatches(sysTracker),
          cleanedCount: sysCleaned,
          maxEntryBytes: prepared.commitBuilder.maxEntryBytes,
        })
        prepared.commitBuilder.setSystem(sysRec, { shareable: cacheCtx.shareableBlocks })
      }
    }
  }

  // 2. contents[] -> 3-track scoping with KV-cache-safe boundary before first model turn
  if (Array.isArray(current.contents)) {
    const origContents = current.contents
    let contentsChanged = false
    const contentsRules = new Set()

    const turnMatch =
      prepared && isContentsFrozen
        ? prepared.resolveTurnPrefix({ codemodeRemaining: promptCodemodeBudgetRef.remaining })
        : { matchedTurnCount: 0, matchedTurns: [], stateBeforeTail: null }

    // Pre-compute leading slice (0..firstModel) billing-dropped turns to freeze leadingInjectionBoundary
    // without touching cached post-firstModel turns.
    let firstModel = cfg.forceAllContentScope ? 0 : firstModelTurn(origContents)
    const leadingPre = new Array(firstModel)
    const leadingDroppedCount = new Array(firstModel).fill(0)
    for (let ti = 0; ti < firstModel; ti += 1) {
      const t = origContents[ti]
      if (cfg.headerOpts.stripBillingHeaders && isPlainObj(t) && Array.isArray(t.parts)) {
        const res = dropBillingParts(t.parts)
        if (res.droppedCount > 0) {
          leadingPre[ti] = { ...t, parts: res.parts }
          leadingDroppedCount[ti] = res.droppedCount
          continue
        }
      }
      leadingPre[ti] = t
    }
    const boundary = cfg.forceAllContentScope ? { turnIdx: -1, partIdx: null } : leadingInjectionBoundary(leadingPre)

    let effectiveMatched = turnMatch.matchedTurnCount
    if (effectiveMatched > 0 && effectiveMatched < firstModel && boundary.turnIdx < effectiveMatched) {
      effectiveMatched = 0
    }
    turnsReusedCount = effectiveMatched
    turnsScannedCount = origContents.length - effectiveMatched

    const nextContents = []
    let turnsMutated = false

    for (let turnIdx = 0; turnIdx < effectiveMatched; turnIdx += 1) {
      const rec = turnMatch.matchedTurns[turnIdx]
      const rawTurn = origContents[turnIdx]
      const reusedTurn = materializeCachedSegment(rec, rawTurn)
      if (reusedTurn !== rawTurn) turnsMutated = true
      nextContents.push(reusedTurn)
      cleanedCount += replayCachedSegmentTelemetry(rec, {
        rulesApplied: contentsRules,
        customMatchTracker: cfg.customMatchTracker,
      })
      promptCodemodeBudgetRef.remaining = rec.stateAfter?.codemodeRemaining ?? promptCodemodeBudgetRef.remaining
      prepared.commitBuilder.addTurn(rec)
    }

    for (let turnIdx = effectiveMatched; turnIdx < origContents.length; turnIdx += 1) {
      const rawTurn = origContents[turnIdx]
      if (!isPlainObj(rawTurn) || !Array.isArray(rawTurn.parts)) {
        nextContents.push(rawTurn)
        if (isContentsFrozen && prepared) {
          const passRec = buildSegmentRecord({
            rawDigest: turnDigests[turnIdx],
            rawValue: rawTurn,
            sanitizedValue: rawTurn,
            changed: false,
            stateIn: { codemodeRemaining: promptCodemodeBudgetRef.remaining },
            stateAfter: { codemodeRemaining: promptCodemodeBudgetRef.remaining },
            maxEntryBytes: prepared.commitBuilder.maxEntryBytes,
          })
          prepared.commitBuilder.addTurn(passRec)
        }
        continue
      }

      const turnStateIn = { codemodeRemaining: promptCodemodeBudgetRef.remaining }
      const turnRules = new Set()
      const turnTracker = cfg.customMatchTracker ? createCustomMatchTracker() : null
      let turnCleaned = 0

      let turn = rawTurn
      if (turnIdx < firstModel) {
        if (leadingDroppedCount[turnIdx] > 0) {
          turn = leadingPre[turnIdx]
          turnCleaned += leadingDroppedCount[turnIdx]
          turnRules.add('waf_billing_part_dropped')
          contentsChanged = true
        }
      } else if (cfg.headerOpts.stripBillingHeaders) {
        const dropRes = dropBillingParts(rawTurn.parts)
        if (dropRes.droppedCount > 0) {
          turn = { ...rawTurn, parts: dropRes.parts }
          turnCleaned += dropRes.droppedCount
          turnRules.add('waf_billing_part_dropped')
          contentsChanged = true
        }
      }

      const isUser = isUserTurn(turn)
      const partsRes = sanitizePartsArray(turn.parts, {
        dropBilling: false,
        cleanFunctionResponseBilling: cfg.cleanFunctionResponseBilling,
        scopeOf: (partIdx) =>
          cfg.forceAllContentScope
            ? PART_SCOPE.CONTENT
            : contentPartScope({ isUser, turnIdx, partIdx, firstModel, boundary }),
        ctxForPart: (partIdx, scope) => ({
          scope,
          location: 'contents',
          turnIdx,
          partIdx,
          firstModel,
          boundary,
          isUser,
          isLeadingPartInTurn:
            !cfg.forceAllContentScope &&
            isUser &&
            turnIdx < firstModel &&
            turnIdx === boundary.turnIdx &&
            boundary.partIdx !== null &&
            partIdx < boundary.partIdx,
          isPrecedingUserTurn:
            !cfg.forceAllContentScope && isUser && turnIdx < firstModel && turnIdx < boundary.turnIdx,
          anchorTag: null,
        }),
        codemodeBudgetRef: promptCodemodeBudgetRef,
        headerOpts: cfg.headerOpts,
        callbacks: cfg.callbacks,
        pruneEmptyParts: cfg.pruneEmptyParts,
        ensureThoughtFirst: cfg.ensureThoughtFirst,
        rulesApplied: turnRules,
        promptCustomRules: cfg.promptCustomRules,
        customMatchTracker: turnTracker,
      })

      let nextTurn = turn
      if (partsRes.changed) {
        nextTurn = { ...turn, parts: partsRes.parts }
        turnsMutated = true
        turnCleaned += partsRes.cleanedCount
      }

      if (cfg.pruneEmptyTurns && nextTurn.parts.length === 0) {
        turnsMutated = true
        turnCleaned += 1
        turnRules.add('waf_empty_turn_pruned')
        cleanedCount += turnCleaned
        mergeRules(contentsRules, turnRules)
        if (turnTracker && cfg.customMatchTracker) {
          replayCachedSegmentTelemetry(
            { customMatches: finalizeCustomMatches(turnTracker) },
            { customMatchTracker: cfg.customMatchTracker },
          )
        }
        prepared?.commitBuilder.stopTurns()
        continue
      }

      cleanedCount += turnCleaned
      mergeRules(contentsRules, turnRules)
      if (turnTracker && cfg.customMatchTracker) {
        replayCachedSegmentTelemetry(
          { customMatches: finalizeCustomMatches(turnTracker) },
          { customMatchTracker: cfg.customMatchTracker },
        )
      }
      nextContents.push(nextTurn)

      if (isContentsFrozen && prepared) {
        const turnRec = buildSegmentRecord({
          rawDigest: turnDigests[turnIdx],
          rawValue: rawTurn,
          sanitizedValue: nextTurn,
          changed: nextTurn !== rawTurn,
          stateIn: turnStateIn,
          stateAfter: { codemodeRemaining: promptCodemodeBudgetRef.remaining },
          rulesApplied: turnRules,
          customMatches: finalizeCustomMatches(turnTracker),
          cleanedCount: turnCleaned,
          maxEntryBytes: prepared.commitBuilder.maxEntryBytes,
        })
        prepared.commitBuilder.addTurn(turnRec)
      }
    }

    prepared?.commitBuilder.recordTurnMetrics(turnsReusedCount, turnsScannedCount)

    if (contentsRules.size > 0) {
      mergeRules(rulesApplied, contentsRules)
      contentsWafChanged = true
    }

    if (contentsChanged || turnsMutated) {
      current = { ...current, contents: nextContents }
      scopesTouched.add('contents')
    }
  }

  // 3. tools[].functionDeclarations[].description -> Header track + separate 20k codemode budget
  //    NEVER touches `name`, `parameters`, `parametersJsonSchema`, or other schema fields.
  if (cfg.sanitizeToolsDescription && Array.isArray(current.tools)) {
    if (prepared?.toolsHit) {
      toolsHitUsed = true
      const hit = prepared.toolsHit
      const reusedTools = materializeCachedSegment(hit, current.tools)
      if (reusedTools !== current.tools) {
        current = { ...current, tools: reusedTools }
      }
      cleanedCount += replayCachedSegmentTelemetry(hit, {
        rulesApplied,
        scopesTouched,
        customMatchTracker: cfg.customMatchTracker,
      })
      prepared.commitBuilder.setTools(hit, { shareable: cacheCtx.shareableBlocks })
    } else {
      const toolsCodemodeBudgetRef = { remaining: PI_CODEMODE_SCAN_MAX_CHARS }
      const toolRules = new Set()
      const toolScopes = new Set()
      const toolTracker = cfg.customMatchTracker ? createCustomMatchTracker() : null
      let toolCleaned = 0
      let toolsChanged = false
      const rawTools = current.tools
      const nextTools = rawTools.map((tool) => {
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
              mergeRules(toolRules, headerRes.rulesApplied)
            }
            if (cfg.toolCustomRules.length > 0 && nextDesc) {
              const customRes = applyWafCustomRulesToText(nextDesc, cfg.toolCustomRules, {
                protectFencedCode: true,
                location: 'tools',
                rulesApplied: toolRules,
                customMatchTracker: toolTracker,
              })
              if (customRes.changed) {
                nextDesc = customRes.text
              }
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
              nextDesc = invokeTextCallback(cfg.callbacks.rewriteToolDescription, nextDesc, toolCtx, toolRules)
            }
            if (nextDesc !== decl.description) {
              declsChanged = true
              toolCleaned += 1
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
        toolScopes.add('tools')
      }
      cleanedCount += toolCleaned
      mergeRules(rulesApplied, toolRules)
      mergeRules(scopesTouched, toolScopes)
      if (toolTracker && cfg.customMatchTracker) {
        replayCachedSegmentTelemetry(
          { customMatches: finalizeCustomMatches(toolTracker) },
          { customMatchTracker: cfg.customMatchTracker },
        )
      }
      if (prepared) {
        const toolRec = buildSegmentRecord({
          rawDigest: toolsDigest,
          rawValue: rawTools,
          sanitizedValue: current.tools,
          changed: toolsChanged,
          rulesApplied: toolRules,
          scopesTouched: toolScopes,
          customMatches: finalizeCustomMatches(toolTracker),
          cleanedCount: toolCleaned,
          maxEntryBytes: prepared.commitBuilder.maxEntryBytes,
        })
        prepared.commitBuilder.setTools(toolRec, { shareable: cacheCtx.shareableBlocks })
      }
    }
  }

  return {
    body: current,
    cleanedCount,
    contentsWafChanged,
    finalCodemodeRemaining: promptCodemodeBudgetRef.remaining,
    prefixCommit: prepared ? prepared.commitBuilder.build() : null,
    prefixCache: prepared
      ? {
          system_hit: systemHitUsed,
          tools_hit: toolsHitUsed,
          turns_reused: turnsReusedCount,
          turns_scanned: turnsScannedCount,
        }
      : null,
  }
}

/**
 * Top-level WAF 429 Gemini payload sanitizer (supports both top-level bodies and `{ request: { ... } }` envelopes).
 * Pure, deterministic, idempotent, copy-on-write, and completely free of hardcoded Antigravity identity copy.
 */
export function sanitizeGeminiPayload(body, options = {}) {
  if (!isPlainObj(body)) {
    return {
      body,
      changed: false,
      cleanedCount: 0,
      rulesApplied: [],
      scopesTouched: [],
      customMatches: [],
      contentsWafChanged: false,
    }
  }

  const {
    cleanUndefined = true,
    processDataUrls = true,
    header: rawHeaderOpts = {},
    cleanFunctionResponseBilling,
    sanitizeToolsDescription = true,
    pruneEmptyParts = true,
    pruneEmptyTurns = true,
    pruneEmptySystemInstruction = true,
    ensureThoughtFirst = true,
    initialCodemodeBudget = PI_CODEMODE_SCAN_MAX_CHARS,
    forceAllContentScope = false,
    customRules = [],
    customMatchTracker: externalCustomMatchTracker = null,
    callbacks: rawCallbacks = {},
    prefixCacheKey = '',
    prefixCacheNamespace = 'gemini_waf',
    prefixCachePolicyDigest = '',
    prefixCacheNow = Date.now(),
    prefixCacheLimits = null,
  } = options || {}

  const headerOpts = {
    stripBillingHeaders: rawHeaderOpts?.stripBillingHeaders ?? true,
    stripSdkIntroLines: rawHeaderOpts?.stripSdkIntroLines ?? true,
    stripCtfPolicy: rawHeaderOpts?.stripCtfPolicy ?? true,
    rewriteAgentGuidelines: rawHeaderOpts?.rewriteAgentGuidelines ?? true,
    rewriteCodemode: rawHeaderOpts?.rewriteCodemode ?? true,
  }
  const effectiveCleanFunctionResponseBilling =
    cleanFunctionResponseBilling === undefined
      ? Boolean(headerOpts.stripBillingHeaders)
      : Boolean(cleanFunctionResponseBilling)

  const compiledCustom = compileWafCustomRules(customRules)
  const promptCustomRules = compiledCustom.filter((r) => r.scope === 'all' || r.scope === 'prompt')
  const toolCustomRules = compiledCustom.filter((r) => r.scope === 'all' || r.scope === 'tools')
  const customMatchTracker =
    externalCustomMatchTracker instanceof Map
      ? externalCustomMatchTracker
      : compiledCustom.length > 0
        ? createCustomMatchTracker()
        : null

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
    normalizeSemanticDirectives:
      rawCallbacks?.normalizeSemanticDirectives === false
        ? null
        : typeof rawCallbacks?.normalizeSemanticDirectives === 'function'
          ? rawCallbacks.normalizeSemanticDirectives
          : headerOpts.rewriteAgentGuidelines
            ? (text) => normalizeSemanticDirectives(text)
            : null,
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
    cleanFunctionResponseBilling: effectiveCleanFunctionResponseBilling,
    sanitizeToolsDescription,
    pruneEmptyParts,
    pruneEmptyTurns,
    pruneEmptySystemInstruction,
    ensureThoughtFirst,
    initialCodemodeBudget,
    forceAllContentScope,
    promptCustomRules,
    toolCustomRules,
    customMatchTracker,
    callbacks,
  }

  const hasCustomFnCallbacks = Boolean(
    typeof rawCallbacks?.normalizeClientIdentity === 'function' ||
      typeof rawCallbacks?.stripPipelineMarkers === 'function' ||
      typeof rawCallbacks?.normalizeSemanticDirectives === 'function' ||
      typeof rawCallbacks?.normalizeSystemIdentity === 'function' ||
      typeof rawCallbacks?.normalizeContentPart === 'function' ||
      typeof rawCallbacks?.dedupeSystemIdentity === 'function' ||
      typeof rawCallbacks?.rewriteToolDescription === 'function',
  )
  const trimmedCacheKey = typeof prefixCacheKey === 'string' ? prefixCacheKey.trim() : ''
  const resolvedPolicyDigest =
    typeof prefixCachePolicyDigest === 'string' && prefixCachePolicyDigest
      ? prefixCachePolicyDigest
      : computePolicyDigest({
          headerOpts,
          cleanFunctionResponseBilling: effectiveCleanFunctionResponseBilling,
          sanitizeToolsDescription,
          pruneEmptyParts,
          pruneEmptyTurns,
          pruneEmptySystemInstruction,
          ensureThoughtFirst,
          customRules,
        })
  const baseCacheCtx = trimmedCacheKey
    ? {
        prefixCacheKey: trimmedCacheKey,
        namespace: String(prefixCacheNamespace || 'gemini_waf'),
        policyDigest: resolvedPolicyDigest,
        shareableBlocks: Boolean(prefixCachePolicyDigest || !hasCustomFnCallbacks),
        now: prefixCacheNow,
        limits: prefixCacheLimits,
      }
    : null

  const rulesApplied = new Set()
  const scopesTouched = new Set()
  let current = body
  let totalCleaned = 0
  let contentsWafChanged = false
  let undefChanged = false

  // Step 0: Deep-clean "[undefined]" placeholder keys across the full payload tree
  if (cleanUndefined) {
    const cleaned = deepCleanUndefined(current, 0)
    if (cleaned !== current) {
      current = cleaned
      undefChanged = true
      totalCleaned += 1
      rulesApplied.add('waf_deep_clean_undefined')
      scopesTouched.add('undefined')
    }
  }

  let prefixCommit = null
  let prefixCache = null
  let finalCodemodeRemaining = initialCodemodeBudget

  // Wrapped `{ request: { ... } }` envelope support
  if (isPlainObj(current.request)) {
    const innerCacheCtx =
      baseCacheCtx && !undefChanged ? { ...baseCacheCtx, namespace: `${baseCacheCtx.namespace}:wrapped` } : null
    const innerRes = sanitizeGeminiPayloadInner(current.request, cfg, rulesApplied, scopesTouched, innerCacheCtx)
    if (innerRes.contentsWafChanged) contentsWafChanged = true
    finalCodemodeRemaining = innerRes.finalCodemodeRemaining
    if (innerRes.prefixCommit) prefixCommit = innerRes.prefixCommit
    if (innerRes.prefixCache) prefixCache = innerRes.prefixCache
    if (innerRes.body !== current.request) {
      current = { ...current, request: innerRes.body }
      totalCleaned += innerRes.cleanedCount
    }
  }

  // Top-level payload
  const topCacheCtx = baseCacheCtx && !undefChanged && !isPlainObj(current.request) ? baseCacheCtx : null
  const topRes = sanitizeGeminiPayloadInner(current, cfg, rulesApplied, scopesTouched, topCacheCtx)
  if (topRes.contentsWafChanged) contentsWafChanged = true
  if (!isPlainObj(current.request)) finalCodemodeRemaining = topRes.finalCodemodeRemaining
  if (topRes.prefixCommit) prefixCommit = topRes.prefixCommit
  if (topRes.prefixCache) prefixCache = topRes.prefixCache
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
    customMatches: finalizeCustomMatches(customMatchTracker),
    contentsWafChanged,
    finalCodemodeRemaining,
    ...(prefixCommit ? { prefixCommit } : {}),
    ...(prefixCache ? { prefixCache } : {}),
  }
}
