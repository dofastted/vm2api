/**
 * Single source of truth (SSOT) loader for the Claude Code wire protocol spec
 * (`config/claude-code-spec.json`, synced identically into CRAG as
 * `src/v2/protocol_spec.json`).
 *
 * Runtime override: set `KIN_CLAUDE_CODE_SPEC_PATH` to load an alternate spec
 * JSON file without rebuilding code.
 */
import crypto from 'node:crypto'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import embeddedDefaultSpec from '../../../../../config/claude-code-spec.json' with { type: 'json' }

const __filename = fileURLToPath(import.meta.url)
const __dirname = path.dirname(__filename)

function isBundledVirtualPath(filePath) {
  const normalized = String(filePath || '').replaceAll('\\', '/')
  return normalized.startsWith('/$bunfs/') || normalized.includes('/$bunfs/')
}

const ROOT_CLAUDE_CODE_SPEC_PATH = path.resolve(
  __dirname,
  '..',
  '..',
  '..',
  '..',
  '..',
  'config',
  'claude-code-spec.json',
)
const LEGACY_CLAUDE_CODE_SPEC_PATH = path.resolve(
  __dirname,
  '..',
  '..',
  '..',
  '..',
  '..',
  'src',
  'config',
  'claude-code-spec.json',
)
export const DEFAULT_CLAUDE_CODE_SPEC_PATH = fs.existsSync(ROOT_CLAUDE_CODE_SPEC_PATH)
  ? ROOT_CLAUDE_CODE_SPEC_PATH
  : fs.existsSync(LEGACY_CLAUDE_CODE_SPEC_PATH)
    ? LEGACY_CLAUDE_CODE_SPEC_PATH
    : ROOT_CLAUDE_CODE_SPEC_PATH
export const EMBEDDED_CLAUDE_CODE_SPEC_PATH = 'embedded:claude-code-spec.json'

const SAFE_FIELD_RE = /^[A-Za-z0-9_.-]{1,64}$/
const MAX_STRIPPED_HEADER_LEN = 256

function freezeSet(items = []) {
  return Object.freeze(new Set(items))
}

function freezeMap(entries = []) {
  return Object.freeze(new Map(entries))
}

function validateLoadedSpec(spec, sourceLabel) {
  if (!spec || typeof spec !== 'object' || typeof spec.claude_version !== 'string') {
    throw new Error(`Invalid Claude Code protocol spec at ${sourceLabel}`)
  }
  return spec
}

function loadEmbeddedDefaultSpec() {
  const spec = validateLoadedSpec(embeddedDefaultSpec, EMBEDDED_CLAUDE_CODE_SPEC_PATH)
  const sha256 = crypto
    .createHash('sha256')
    .update(`${JSON.stringify(spec, null, 2)}\n`, 'utf8')
    .digest('hex')
  return { spec, sha256, filePath: EMBEDDED_CLAUDE_CODE_SPEC_PATH }
}

export function loadClaudeCodeSpecFromFile(
  filePath = null,
  { defaultSpecPath = DEFAULT_CLAUDE_CODE_SPEC_PATH, modulePath = __filename } = {},
) {
  const explicitPath = filePath || process.env.KIN_CLAUDE_CODE_SPEC_PATH
  if (!explicitPath && isBundledVirtualPath(modulePath)) {
    return loadEmbeddedDefaultSpec()
  }
  const resolved = path.resolve(explicitPath || defaultSpecPath)
  let raw
  try {
    raw = fs.readFileSync(resolved, 'utf8')
  } catch (err) {
    if (!explicitPath && err?.code === 'ENOENT') {
      return loadEmbeddedDefaultSpec()
    }
    throw err
  }
  const spec = validateLoadedSpec(JSON.parse(raw), resolved)
  const sha256 = crypto.createHash('sha256').update(raw, 'utf8').digest('hex')
  return { spec, sha256, filePath: resolved }
}

const loaded = loadClaudeCodeSpecFromFile()

export const CLAUDE_CODE_SPEC = loaded.spec
export const CLAUDE_CODE_SPEC_VERSION = loaded.spec.claude_version
export const CLAUDE_CODE_SPEC_SHA256 = loaded.sha256
export const CLAUDE_CODE_SPEC_PATH = loaded.filePath

const tlf = CLAUDE_CODE_SPEC.top_level_fields
const nested = CLAUDE_CODE_SPEC.nested_schemas
const wireDefaults = CLAUDE_CODE_SPEC.wire_defaults
const modelGroups = CLAUDE_CODE_SPEC.model_groups

export const SPEC_UNKNOWN_TOP_KEY_POLICY = tlf.unknown_policy === 'reject' ? 'reject' : 'strip'
export const SPEC_CORE_TOP_KEYS = freezeSet(tlf.core)
export const SPEC_CONDITIONAL_TOP_RULES = freezeMap(Object.entries(tlf.conditional || {}))
export const SPEC_CAPABILITY_GATED_TOP_KEYS = freezeMap(
  Object.entries(tlf.conditional || {})
    .filter(([, rule]) => typeof rule?.capability === 'string' && rule.capability)
    .map(([key, rule]) => [key, rule.capability]),
)
export const SPEC_SILENT_STRIP_TOP_KEYS = freezeSet(tlf.silent_strip)
export const SPEC_CRAG_INTERNAL_TOP_KEYS = freezeSet(tlf.crag_internal)
export const SPEC_REJECT_UNREPRESENTABLE_TOP_KEYS = freezeSet(tlf.reject_unrepresentable)

export const SPEC_ALL_ALLOWED_TOP_KEYS = freezeSet([
  ...SPEC_CORE_TOP_KEYS,
  ...SPEC_CONDITIONAL_TOP_RULES.keys(),
  ...SPEC_CRAG_INTERNAL_TOP_KEYS,
])

export const SPEC_PROVIDER_TOOL_NAMES = freezeMap(Object.entries(nested.provider_tool_names || {}))
export const SPEC_PROVIDER_EXECUTION_NAMES = freezeSet([
  ...SPEC_PROVIDER_TOOL_NAMES.values(),
  ...(nested.provider_execution_extra_names || []),
])
export const SPEC_PROVIDER_HISTORY_BLOCK_TYPES = freezeSet(nested.provider_history_block_types)

export const SPEC_NESTED_KEYS = Object.freeze({
  thinking: freezeSet(nested.thinking_keys),
  toolChoice: freezeSet(nested.tool_choice_keys),
  outputConfig: freezeSet(nested.output_config_keys),
  contextManagement: freezeSet(nested.context_management_keys),
  message: freezeSet(nested.message_keys),
  cacheControl: freezeSet(nested.cache_control_keys),
  customTool: freezeSet(nested.custom_tool_keys),
  advisorTool: freezeSet(nested.advisor_tool_keys),
  blockByType: Object.freeze(
    Object.fromEntries(Object.entries(nested.block_keys_by_type || {}).map(([k, v]) => [k, freezeSet(v)])),
  ),
  inlineToolByType: Object.freeze(
    Object.fromEntries(Object.entries(nested.inline_tool_keys_by_type || {}).map(([k, v]) => [k, freezeSet(v)])),
  ),
})

export const SPEC_DEFAULT_BETAS = Object.freeze({
  default: Object.freeze([...(wireDefaults.default_betas?.default || [])]),
  haiku55: Object.freeze([...(wireDefaults.default_betas?.haiku_5_5 || [])]),
  haikuLegacy: Object.freeze([...(wireDefaults.default_betas?.haiku_legacy || [])]),
  auto: Object.freeze([...(wireDefaults.default_betas?.auto || [])]),
})

export const SPEC_KNOWN_BETAS = freezeSet(wireDefaults.known_betas)

export const SPEC_MODEL_GROUPS = Object.freeze({
  perTurn: freezeSet(modelGroups.per_turn_models),
  midToolChange: freezeSet(modelGroups.mid_tool_change_models),
  midOutputConfig: freezeSet(modelGroups.mid_output_config_models),
  fastMode: freezeSet(modelGroups.fast_mode_models),
  legacyFastMode: freezeSet(modelGroups.legacy_fast_mode_models),
})

export function isLegacyHaikuModelId(modelId = '') {
  const id = String(modelId || '')
  return /haiku/i.test(id) && !/haiku-5/i.test(id)
}

/**
 * Format stripped out-of-spec top-level field names for the `x-kin-spec-stripped`
 * diagnostic header (bounded length, sanitized identifier tokens only).
 */
export function formatSpecStrippedHeader(fields = []) {
  if (!Array.isArray(fields) || fields.length === 0) return ''
  const unique = []
  const seen = new Set()
  for (const raw of fields) {
    const token = String(raw || '').trim()
    if (!token || seen.has(token) || !SAFE_FIELD_RE.test(token)) continue
    seen.add(token)
    unique.push(token)
  }
  if (!unique.length) return ''
  let out = ''
  for (const token of unique) {
    const next = out ? `${out},${token}` : token
    if (next.length > MAX_STRIPPED_HEADER_LEN) break
    out = next
  }
  return out
}

/**
 * Enforce atomic pairing between spec conditional body fields and their
 * `required_beta` tokens: if a field's required beta is absent from the final
 * allowed header (e.g. sticky-rejected or forbidden for legacy Haiku), strip
 * the body field so upstream never receives a field without its beta gate.
 */
export function enforceSpecAtomicBetaPairing(body, allowedBetas = [], { model = '' } = {}) {
  if (!body || typeof body !== 'object' || Array.isArray(body)) {
    return { body, strippedFields: [] }
  }
  const betaSet = new Set(
    (Array.isArray(allowedBetas) ? allowedBetas : String(allowedBetas || '').split(','))
      .map((t) => String(t || '').trim())
      .filter(Boolean),
  )
  const legacyHaiku = isLegacyHaikuModelId(model || body.model)
  let out = body
  const strippedFields = []

  const dropKey = (key) => {
    if (!Object.hasOwn(out, key)) return
    if (out === body) out = { ...body }
    delete out[key]
    strippedFields.push(key)
  }

  for (const [key, rule] of SPEC_CONDITIONAL_TOP_RULES.entries()) {
    if (!Object.hasOwn(out, key) || out[key] == null) continue
    if (rule.forbid_legacy_haiku && legacyHaiku) {
      dropKey(key)
      continue
    }
    if (typeof rule.required_beta === 'string' && rule.required_beta && !betaSet.has(rule.required_beta)) {
      dropKey(key)
      continue
    }
    if (key === 'fallbacks') {
      const val = out.fallbacks
      if (val === 'default' && rule.beta_default && !betaSet.has(rule.beta_default)) {
        dropKey(key)
      } else if (Array.isArray(val) && val.length > 0 && rule.beta_list && !betaSet.has(rule.beta_list)) {
        dropKey(key)
      }
    }
  }

  return { body: out, strippedFields }
}
