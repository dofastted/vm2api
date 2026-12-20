/**
 * Single source of truth (SSOT) loader and dynamic policy resolver for the
 * Gemini / CRAGGemini ACP protocol spec (`config/agy-acp-spec.json`,
 * synced byte-identically into `antigravity-cli-proxy/src/acp_spec.json`).
 *
 * Runtime override precedence (highest -> lowest):
 * 1. Live worker `/status` `protocol_capabilities` (`max_acp_prompt_text_bytes`,
 *    `prompt_overflow_policy`, `extra_allowed_body_keys`, `min_agy_version`).
 * 2. Panel routing config `routing.gemini.acp_overrides` (hot-editable via PUT /api/panel/routing).
 * 3. External spec JSON override via `process.env.KIN_AGY_ACP_SPEC_PATH`.
 * 4. Bundled `config/agy-acp-spec.json`.
 * Exception: when both 1 and 2 set them, `max_acp_prompt_text_bytes` takes the smaller value and
 * `prompt_overflow_policy` is `reject` if either side says `reject`, so neither side can loosen the other.
 */

import crypto from 'node:crypto'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

const __filename = fileURLToPath(import.meta.url)
const __dirname = path.dirname(__filename)

const ROOT_AGY_ACP_SPEC_PATH = path.resolve(__dirname, '..', '..', '..', '..', '..', 'config', 'agy-acp-spec.json')
const LEGACY_AGY_ACP_SPEC_PATH = path.resolve(
  __dirname,
  '..',
  '..',
  '..',
  '..',
  '..',
  'src',
  'config',
  'agy-acp-spec.json',
)
export const DEFAULT_AGY_ACP_SPEC_PATH = fs.existsSync(ROOT_AGY_ACP_SPEC_PATH)
  ? ROOT_AGY_ACP_SPEC_PATH
  : fs.existsSync(LEGACY_AGY_ACP_SPEC_PATH)
    ? LEGACY_AGY_ACP_SPEC_PATH
    : ROOT_AGY_ACP_SPEC_PATH

export const AGY_ACP_OVERFLOW_POLICIES = Object.freeze(['truncate', 'reject'])

const SAFE_BODY_KEY_RE = /^[A-Za-z0-9_.-]{1,64}$/
const SAFE_MIME_RE = /^[a-z0-9][a-z0-9!#$&^_.+-]{0,63}\/[a-z0-9][a-z0-9!#$&^_.+-]{0,127}$/
const SEMVER_PARTS_RE = /^(\d+)\.(\d+)\.(\d+)(?:-([A-Za-z0-9._-]+))?$/

const MAX_EXTRA_BODY_KEYS = 64
const MAX_EXTRA_TEXT_MIMES = 64
const MIN_ACP_PROMPT_BYTES = 16_384
const MAX_ACP_PROMPT_BYTES = 4 * 1024 * 1024

function freezeSet(items = []) {
  return Object.freeze(new Set(items))
}

function asObject(raw) {
  return raw && typeof raw === 'object' && !Array.isArray(raw) ? raw : null
}

function typedError(message, code) {
  const err = new TypeError(message)
  err.code = code
  return err
}

export function normalizeAcpMime(mimeType) {
  const normalized = String(mimeType || '')
    .trim()
    .toLowerCase()
    .split(';')[0]
    .trim()
  return normalized === 'image/jpg' ? 'image/jpeg' : normalized
}

export function parseSemver(raw) {
  const trimmed = String(raw || '').trim()
  const m = SEMVER_PARTS_RE.exec(trimmed)
  if (!m) return null
  return {
    major: Number(m[1]),
    minor: Number(m[2]),
    patch: Number(m[3]),
    prerelease: m[4] || '',
  }
}

export function compareSemver(a, b) {
  const pa = parseSemver(a)
  const pb = parseSemver(b)
  if (!pa || !pb) return null
  if (pa.major !== pb.major) return pa.major < pb.major ? -1 : 1
  if (pa.minor !== pb.minor) return pa.minor < pb.minor ? -1 : 1
  if (pa.patch !== pb.patch) return pa.patch < pb.patch ? -1 : 1
  if (pa.prerelease === pb.prerelease) return 0
  if (!pa.prerelease) return 1
  if (!pb.prerelease) return -1
  return pa.prerelease < pb.prerelease ? -1 : 1
}

export function agyVersionMeetsMin(version, minVersion = MIN_AGY_VERSION) {
  const cmp = compareSemver(version, minVersion)
  if (cmp === null) return null
  return cmp >= 0
}

export function loadAgyAcpSpecFromFile(filePath = null) {
  const resolved = path.resolve(filePath || process.env.KIN_AGY_ACP_SPEC_PATH || DEFAULT_AGY_ACP_SPEC_PATH)
  const rawBuf = fs.readFileSync(resolved)
  const raw = rawBuf.toString('utf8')
  const spec = JSON.parse(raw)
  if (
    !spec ||
    typeof spec !== 'object' ||
    spec.schema_version !== 1 ||
    typeof spec.min_agy_version !== 'string' ||
    !parseSemver(spec.min_agy_version) ||
    !spec.limits ||
    !Number.isInteger(spec.limits.max_acp_prompt_text_bytes) ||
    spec.limits.max_acp_prompt_text_bytes < MIN_ACP_PROMPT_BYTES ||
    !Number.isInteger(spec.limits.max_system_prompt_append_bytes) ||
    spec.limits.max_system_prompt_append_bytes < MIN_ACP_PROMPT_BYTES ||
    !spec.top_level_fields ||
    !Array.isArray(spec.top_level_fields.allowed_body_keys) ||
    spec.top_level_fields.allowed_body_keys.length === 0 ||
    !spec.media
  ) {
    throw new Error(`Invalid AGY ACP protocol spec at ${resolved}`)
  }
  const sha256 = crypto.createHash('sha256').update(rawBuf).digest('hex')
  return { spec, sha256, filePath: resolved }
}

const loaded = loadAgyAcpSpecFromFile()

export const AGY_ACP_SPEC = loaded.spec
export const AGY_ACP_SPEC_SHA256 = loaded.sha256
export const AGY_ACP_SPEC_PATH = loaded.filePath

export const MIN_AGY_VERSION = AGY_ACP_SPEC.min_agy_version
export const CALIBRATED_AGY_VERSION = AGY_ACP_SPEC.calibrated_agy_version
export const DEFAULT_MAX_ACP_PROMPT_TEXT_BYTES = AGY_ACP_SPEC.limits.max_acp_prompt_text_bytes
export const DEFAULT_MAX_ACP_SYSTEM_PROMPT_APPEND_BYTES = AGY_ACP_SPEC.limits.max_system_prompt_append_bytes
export const DEFAULT_MAX_ACP_TOOL_NAME_CHARS = AGY_ACP_SPEC.limits.max_tool_name_chars
export const DEFAULT_PROMPT_OVERFLOW_POLICY =
  AGY_ACP_SPEC.limits.prompt_overflow_policy === 'reject' ? 'reject' : 'truncate'

export const AGY_ACP_ALLOWED_BODY_KEYS = freezeSet([
  ...(AGY_ACP_SPEC.top_level_fields.allowed_body_keys || []),
  ...(AGY_ACP_SPEC.top_level_fields.extra_allowed_body_keys || []),
])

export const AGY_ACP_ALLOWED_INLINE_IMAGE_MIMES = freezeSet(
  (AGY_ACP_SPEC.media.allowed_inline_image_mimes || []).map(normalizeAcpMime).filter(Boolean),
)

const DEFAULT_DECODABLE_PREFIXES = Object.freeze(
  (AGY_ACP_SPEC.media.decodable_text_mime_prefixes || []).map(normalizeAcpMime).filter(Boolean),
)
const DEFAULT_DECODABLE_EXACT = freezeSet(
  (AGY_ACP_SPEC.media.decodable_text_exact_mimes || []).map(normalizeAcpMime).filter(Boolean),
)
const DEFAULT_DECODABLE_APP_SUFFIXES = Object.freeze(
  (AGY_ACP_SPEC.media.decodable_text_app_suffixes || [])
    .map((s) =>
      String(s || '')
        .trim()
        .toLowerCase(),
    )
    .filter(Boolean),
)

export const DEFAULT_GEMINI_ACP_OVERRIDES = Object.freeze({
  extra_allowed_body_keys: Object.freeze([]),
  max_acp_prompt_text_bytes: null,
  prompt_overflow_policy: null,
  extra_decodable_text_mimes: Object.freeze([]),
})

function sanitizeStringList(items, { pattern, lowercase = false, maxCount }) {
  if (!Array.isArray(items)) return []
  const out = []
  const seen = new Set()
  for (const raw of items) {
    if (typeof raw !== 'string') continue
    const token = lowercase ? normalizeAcpMime(raw) : raw.trim()
    if (!token || seen.has(token) || !pattern.test(token)) continue
    seen.add(token)
    out.push(token)
    if (out.length >= maxCount) break
  }
  return out
}

export function validateGeminiAcpOverridesPatch(raw, fieldPath = 'gemini.acp_overrides') {
  if (raw === undefined || raw === null) return
  const obj = asObject(raw)
  if (!obj) throw typedError(`${fieldPath} 必须是对象`, 'invalid_gemini_acp_overrides')

  if (Object.hasOwn(obj, 'extra_allowed_body_keys') && obj.extra_allowed_body_keys !== undefined) {
    if (!Array.isArray(obj.extra_allowed_body_keys)) {
      throw typedError(`${fieldPath}.extra_allowed_body_keys 必须是字符串数组`, 'invalid_gemini_acp_overrides')
    }
    if (obj.extra_allowed_body_keys.length > MAX_EXTRA_BODY_KEYS) {
      throw typedError(
        `${fieldPath}.extra_allowed_body_keys 最多允许 ${MAX_EXTRA_BODY_KEYS} 项`,
        'invalid_gemini_acp_overrides',
      )
    }
    for (const key of obj.extra_allowed_body_keys) {
      if (typeof key !== 'string' || !SAFE_BODY_KEY_RE.test(key.trim())) {
        throw typedError(`${fieldPath}.extra_allowed_body_keys 包含无效字段名`, 'invalid_gemini_acp_overrides')
      }
    }
  }

  if (
    Object.hasOwn(obj, 'max_acp_prompt_text_bytes') &&
    obj.max_acp_prompt_text_bytes !== undefined &&
    obj.max_acp_prompt_text_bytes !== null
  ) {
    const val = obj.max_acp_prompt_text_bytes
    if (typeof val !== 'number' || !Number.isInteger(val) || val < MIN_ACP_PROMPT_BYTES || val > MAX_ACP_PROMPT_BYTES) {
      throw typedError(
        `${fieldPath}.max_acp_prompt_text_bytes 必须是 ${MIN_ACP_PROMPT_BYTES} 到 ${MAX_ACP_PROMPT_BYTES} 之间的整数或 null`,
        'invalid_gemini_acp_overrides',
      )
    }
  }

  if (
    Object.hasOwn(obj, 'prompt_overflow_policy') &&
    obj.prompt_overflow_policy !== undefined &&
    obj.prompt_overflow_policy !== null
  ) {
    if (
      typeof obj.prompt_overflow_policy !== 'string' ||
      !AGY_ACP_OVERFLOW_POLICIES.includes(obj.prompt_overflow_policy)
    ) {
      throw typedError(
        `${fieldPath}.prompt_overflow_policy 必须是 truncate、reject 或 null`,
        'invalid_gemini_acp_overrides',
      )
    }
  }

  if (Object.hasOwn(obj, 'extra_decodable_text_mimes') && obj.extra_decodable_text_mimes !== undefined) {
    if (!Array.isArray(obj.extra_decodable_text_mimes)) {
      throw typedError(`${fieldPath}.extra_decodable_text_mimes 必须是字符串数组`, 'invalid_gemini_acp_overrides')
    }
    if (obj.extra_decodable_text_mimes.length > MAX_EXTRA_TEXT_MIMES) {
      throw typedError(
        `${fieldPath}.extra_decodable_text_mimes 最多允许 ${MAX_EXTRA_TEXT_MIMES} 项`,
        'invalid_gemini_acp_overrides',
      )
    }
    for (const rawMime of obj.extra_decodable_text_mimes) {
      const mime = typeof rawMime === 'string' ? normalizeAcpMime(rawMime) : ''
      if (!mime || !SAFE_MIME_RE.test(mime) || mime === 'image/svg+xml' || mime.startsWith('image/')) {
        throw typedError(
          `${fieldPath}.extra_decodable_text_mimes 包含无效或禁止的 MIME 类型`,
          'invalid_gemini_acp_overrides',
        )
      }
    }
  }
}

export function normalizeGeminiAcpOverrides(raw = null) {
  const src = asObject(raw) || {}
  const rawMax = src.max_acp_prompt_text_bytes
  const maxBytes =
    typeof rawMax === 'number' &&
    Number.isInteger(rawMax) &&
    rawMax >= MIN_ACP_PROMPT_BYTES &&
    rawMax <= MAX_ACP_PROMPT_BYTES
      ? rawMax
      : null
  const policy =
    typeof src.prompt_overflow_policy === 'string' && AGY_ACP_OVERFLOW_POLICIES.includes(src.prompt_overflow_policy)
      ? src.prompt_overflow_policy
      : null
  const extraKeys = sanitizeStringList(src.extra_allowed_body_keys, {
    pattern: SAFE_BODY_KEY_RE,
    maxCount: MAX_EXTRA_BODY_KEYS,
  })
  const extraMimes = sanitizeStringList(src.extra_decodable_text_mimes, {
    pattern: SAFE_MIME_RE,
    lowercase: true,
    maxCount: MAX_EXTRA_TEXT_MIMES,
  }).filter((m) => m !== 'image/svg+xml' && !m.startsWith('image/'))

  return {
    extra_allowed_body_keys: extraKeys,
    max_acp_prompt_text_bytes: maxBytes,
    prompt_overflow_policy: policy,
    extra_decodable_text_mimes: extraMimes,
  }
}

export function mergeGeminiAcpOverrides(previous = null, patch = null) {
  const prev = normalizeGeminiAcpOverrides(previous)
  const src = asObject(patch)
  if (!src) return prev
  return normalizeGeminiAcpOverrides({
    ...prev,
    ...src,
  })
}

export function isAcpDecodableTextMime(mimeType, { extraMimes = null, spec = AGY_ACP_SPEC } = {}) {
  const m = normalizeAcpMime(mimeType)
  if (!m || m === 'image/svg+xml' || m.startsWith('image/')) return false

  const prefixes =
    spec === AGY_ACP_SPEC
      ? DEFAULT_DECODABLE_PREFIXES
      : (spec?.media?.decodable_text_mime_prefixes || []).map(normalizeAcpMime).filter(Boolean)
  for (const prefix of prefixes) {
    if (m.startsWith(prefix)) return true
  }

  const exactSet =
    spec === AGY_ACP_SPEC
      ? DEFAULT_DECODABLE_EXACT
      : new Set((spec?.media?.decodable_text_exact_mimes || []).map(normalizeAcpMime).filter(Boolean))
  if (exactSet.has(m)) return true

  if (m.startsWith('application/')) {
    const suffixes =
      spec === AGY_ACP_SPEC
        ? DEFAULT_DECODABLE_APP_SUFFIXES
        : (spec?.media?.decodable_text_app_suffixes || [])
            .map((s) =>
              String(s || '')
                .trim()
                .toLowerCase(),
            )
            .filter(Boolean)
    for (const suffix of suffixes) {
      if (m.endsWith(suffix)) return true
    }
  }

  if (extraMimes) {
    if (extraMimes instanceof Set) {
      if (extraMimes.has(m)) return true
    } else if (Array.isArray(extraMimes)) {
      for (const item of extraMimes) {
        if (normalizeAcpMime(item) === m) return true
      }
    }
  }
  return false
}

export function resolveEffectiveAgyAcpPolicy({
  spec = AGY_ACP_SPEC,
  routingOverrides = null,
  targetProtocolCapabilities = null,
} = {}) {
  const overrides = normalizeGeminiAcpOverrides(routingOverrides)
  const caps = asObject(targetProtocolCapabilities) || {}

  const capMaxBytes =
    typeof caps.max_acp_prompt_text_bytes === 'number' &&
    Number.isInteger(caps.max_acp_prompt_text_bytes) &&
    caps.max_acp_prompt_text_bytes >= MIN_ACP_PROMPT_BYTES &&
    caps.max_acp_prompt_text_bytes <= MAX_ACP_PROMPT_BYTES
      ? caps.max_acp_prompt_text_bytes
      : null

  const capPolicy =
    typeof caps.prompt_overflow_policy === 'string' && AGY_ACP_OVERFLOW_POLICIES.includes(caps.prompt_overflow_policy)
      ? caps.prompt_overflow_policy
      : null

  const capExtraKeys = sanitizeStringList(caps.extra_allowed_body_keys, {
    pattern: SAFE_BODY_KEY_RE,
    maxCount: MAX_EXTRA_BODY_KEYS,
  })

  const baseAllowed = spec?.top_level_fields?.allowed_body_keys || []
  const specExtra = spec?.top_level_fields?.extra_allowed_body_keys || []
  const extraAllowedBodyKeys = [...new Set([...specExtra, ...overrides.extra_allowed_body_keys, ...capExtraKeys])]
  const allowedBodyKeys = new Set([...baseAllowed, ...extraAllowedBodyKeys])

  const extraDecodableTextMimes = new Set(overrides.extra_decodable_text_mimes)

  const overrideMaxBytes = overrides.max_acp_prompt_text_bytes
  const maxAcpPromptTextBytes =
    capMaxBytes !== null && overrideMaxBytes !== null
      ? Math.min(capMaxBytes, overrideMaxBytes)
      : (capMaxBytes ??
        overrideMaxBytes ??
        spec?.limits?.max_acp_prompt_text_bytes ??
        DEFAULT_MAX_ACP_PROMPT_TEXT_BYTES)

  const promptOverflowPolicy =
    capPolicy === 'reject' || overrides.prompt_overflow_policy === 'reject'
      ? 'reject'
      : (capPolicy ??
        overrides.prompt_overflow_policy ??
        (spec?.limits?.prompt_overflow_policy === 'reject' ? 'reject' : DEFAULT_PROMPT_OVERFLOW_POLICY))

  const maxSystemPromptAppendBytes =
    spec?.limits?.max_system_prompt_append_bytes ?? DEFAULT_MAX_ACP_SYSTEM_PROMPT_APPEND_BYTES

  const maxToolNameChars = spec?.limits?.max_tool_name_chars ?? DEFAULT_MAX_ACP_TOOL_NAME_CHARS

  const minAgyVersion =
    typeof caps.min_agy_version === 'string' && parseSemver(caps.min_agy_version)
      ? caps.min_agy_version
      : spec?.min_agy_version || MIN_AGY_VERSION

  return {
    specSha256: spec === AGY_ACP_SPEC ? AGY_ACP_SPEC_SHA256 : null,
    minAgyVersion,
    maxAcpPromptTextBytes,
    promptOverflowPolicy,
    maxSystemPromptAppendBytes,
    maxToolNameChars,
    allowedBodyKeys,
    extraAllowedBodyKeys,
    extraDecodableTextMimes,
    escapeSlashInAcp: spec?.text_hygiene?.escape_slash_in_acp === true,
  }
}
