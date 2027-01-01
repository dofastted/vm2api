#!/usr/bin/env node
/**
 * Validate and sync the Gemini / CRAGGemini ACP protocol SSOT spec
 * (`config/agy-acp-spec.json`, mirrored byte-identically into
 * `antigravity-cli-proxy/src/acp_spec.json`).
 *
 * Usage:
 *   # Validate vm2api spec schema & optional cross-repo SHA-256 parity (CI-safe):
 *   node tools/spec/sync-agy-acp-spec.mjs --check \
 *     [--kernel-spec /path/to/antigravity-cli-proxy/src/acp_spec.json]
 *
 *   # Sync vm2api spec -> CRAGGemini kernel spec:
 *   node tools/spec/sync-agy-acp-spec.mjs --sync-kernel /path/to/antigravity-cli-proxy/src/acp_spec.json
 *
 *   # Pull CRAGGemini kernel spec -> vm2api spec:
 *   node tools/spec/sync-agy-acp-spec.mjs --from-kernel /path/to/antigravity-cli-proxy/src/acp_spec.json
 */

import crypto from 'node:crypto'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

const __filename = fileURLToPath(import.meta.url)
const __dirname = path.dirname(__filename)
const REPO_ROOT = path.resolve(__dirname, '../..')
const DEFAULT_SPEC_PATH = path.join(REPO_ROOT, 'config', 'agy-acp-spec.json')

const SCHEMA_VERSION = 1
const SEMVER_RE = /^\d+\.\d+\.\d+(?:-[A-Za-z0-9._-]+)?$/
const FIELD_KEY_RE = /^[A-Za-z0-9_.-]{1,64}$/
const MIME_RE = /^[a-z0-9][a-z0-9!#$&^_.+-]{0,63}\/[a-z0-9][a-z0-9!#$&^_.+-]{0,127}$/
const AUDIO_MIME_RE = /^audio\/[a-z0-9][a-z0-9!#$&^_.+-]{0,127}$/
const VIDEO_MIME_RE = /^video\/[a-z0-9][a-z0-9!#$&^_.+-]{0,127}$/
const MIME_PREFIX_RE = /^[a-z0-9][a-z0-9!#$&^_.+-]{0,63}\/$/
const MIME_SUFFIX_RE = /^\+[a-z0-9][a-z0-9.-]{0,31}$/
// Upper bound for any media byte cap in the spec (aligned with CRAGGemini MAX_REQUEST_MEDIA_BYTES_CAP).
const MAX_REQUEST_MEDIA_BYTES_CAP = 48 * 1024 * 1024

function sha256Of(buf) {
  return crypto.createHash('sha256').update(buf).digest('hex')
}

function assertStringArray(value, label, { allowEmpty = false, pattern = null } = {}) {
  if (!Array.isArray(value)) throw new Error(`${label} must be an array`)
  if (!allowEmpty && value.length === 0) throw new Error(`${label} must be non-empty`)
  const seen = new Set()
  for (const item of value) {
    if (typeof item !== 'string' || !item.trim()) {
      throw new Error(`${label} entries must be non-empty strings`)
    }
    if (pattern && !pattern.test(item)) {
      throw new Error(`${label} contains invalid entry: ${item}`)
    }
    if (seen.has(item)) {
      throw new Error(`${label} contains duplicate entry: ${item}`)
    }
    seen.add(item)
  }
}

export function validateAgyAcpSpecObject(spec, sourceLabel = 'agy-acp-spec.json') {
  if (!spec || typeof spec !== 'object' || Array.isArray(spec)) {
    throw new Error(`${sourceLabel}: root must be a JSON object`)
  }
  if (spec.schema_version !== SCHEMA_VERSION) {
    throw new Error(`${sourceLabel}: schema_version must be ${SCHEMA_VERSION}`)
  }
  if (typeof spec.min_agy_version !== 'string' || !SEMVER_RE.test(spec.min_agy_version)) {
    throw new Error(`${sourceLabel}: invalid min_agy_version`)
  }
  if (typeof spec.calibrated_agy_version !== 'string' || !SEMVER_RE.test(spec.calibrated_agy_version)) {
    throw new Error(`${sourceLabel}: invalid calibrated_agy_version`)
  }

  const limits = spec.limits
  if (!limits || typeof limits !== 'object' || Array.isArray(limits)) {
    throw new Error(`${sourceLabel}: limits must be an object`)
  }
  if (
    !Number.isInteger(limits.max_acp_prompt_text_bytes) ||
    limits.max_acp_prompt_text_bytes < 1024 ||
    limits.max_acp_prompt_text_bytes > 4 * 1024 * 1024
  ) {
    throw new Error(`${sourceLabel}: limits.max_acp_prompt_text_bytes out of range`)
  }
  if (!['truncate', 'reject'].includes(limits.prompt_overflow_policy)) {
    throw new Error(`${sourceLabel}: limits.prompt_overflow_policy must be truncate or reject`)
  }
  if (
    !Number.isInteger(limits.max_system_prompt_append_bytes) ||
    limits.max_system_prompt_append_bytes < 4096 ||
    limits.max_system_prompt_append_bytes > 64 * 1024 * 1024
  ) {
    throw new Error(`${sourceLabel}: limits.max_system_prompt_append_bytes out of range`)
  }
  if (
    !Number.isInteger(limits.max_tool_name_chars) ||
    limits.max_tool_name_chars < 1 ||
    limits.max_tool_name_chars > 256
  ) {
    throw new Error(`${sourceLabel}: limits.max_tool_name_chars out of range`)
  }

  const tlf = spec.top_level_fields
  if (!tlf || typeof tlf !== 'object' || Array.isArray(tlf)) {
    throw new Error(`${sourceLabel}: top_level_fields must be an object`)
  }
  if (!['reject', 'strip'].includes(tlf.unknown_policy)) {
    throw new Error(`${sourceLabel}: top_level_fields.unknown_policy must be reject or strip`)
  }
  assertStringArray(tlf.allowed_body_keys, `${sourceLabel}: top_level_fields.allowed_body_keys`, {
    allowEmpty: false,
    pattern: FIELD_KEY_RE,
  })
  assertStringArray(tlf.extra_allowed_body_keys, `${sourceLabel}: top_level_fields.extra_allowed_body_keys`, {
    allowEmpty: true,
    pattern: FIELD_KEY_RE,
  })

  const media = spec.media
  if (!media || typeof media !== 'object' || Array.isArray(media)) {
    throw new Error(`${sourceLabel}: media must be an object`)
  }
  assertStringArray(media.allowed_inline_image_mimes, `${sourceLabel}: media.allowed_inline_image_mimes`, {
    allowEmpty: false,
    pattern: MIME_RE,
  })
  assertStringArray(media.allowed_inline_document_mimes, `${sourceLabel}: media.allowed_inline_document_mimes`, {
    allowEmpty: false,
    pattern: MIME_RE,
  })
  if (!media.allowed_inline_document_mimes.some((mime) => mime.toLowerCase() === 'application/pdf')) {
    throw new Error(`${sourceLabel}: media.allowed_inline_document_mimes must include application/pdf`)
  }
  if (typeof media.native_pdf_min_agy_version !== 'string' || !SEMVER_RE.test(media.native_pdf_min_agy_version)) {
    throw new Error(`${sourceLabel}: invalid media.native_pdf_min_agy_version`)
  }
  if (typeof media.native_av_min_agy_version !== 'string' || !SEMVER_RE.test(media.native_av_min_agy_version)) {
    throw new Error(`${sourceLabel}: invalid media.native_av_min_agy_version`)
  }
  for (const optionalVersionKey of [
    'native_office_documents_min_agy_version',
    'native_media_options_min_agy_version',
    'native_heic_images_min_agy_version',
  ]) {
    if (
      media[optionalVersionKey] !== undefined &&
      (typeof media[optionalVersionKey] !== 'string' || !SEMVER_RE.test(media[optionalVersionKey]))
    ) {
      throw new Error(`${sourceLabel}: invalid media.${optionalVersionKey}`)
    }
  }
  assertStringArray(media.allowed_inline_audio_mimes, `${sourceLabel}: media.allowed_inline_audio_mimes`, {
    allowEmpty: false,
    pattern: AUDIO_MIME_RE,
  })
  const allowedAudioSet = new Set(media.allowed_inline_audio_mimes)
  const audioAliases = media.inline_audio_mime_aliases
  if (!audioAliases || typeof audioAliases !== 'object' || Array.isArray(audioAliases)) {
    throw new Error(`${sourceLabel}: media.inline_audio_mime_aliases must be an object`)
  }
  for (const [aliasMime, canonicalMime] of Object.entries(audioAliases)) {
    if (!AUDIO_MIME_RE.test(aliasMime)) {
      throw new Error(`${sourceLabel}: media.inline_audio_mime_aliases contains invalid key: ${aliasMime}`)
    }
    if (typeof canonicalMime !== 'string' || !AUDIO_MIME_RE.test(canonicalMime)) {
      throw new Error(`${sourceLabel}: media.inline_audio_mime_aliases[${aliasMime}] must be a valid audio/* MIME`)
    }
    if (!allowedAudioSet.has(canonicalMime)) {
      throw new Error(
        `${sourceLabel}: media.inline_audio_mime_aliases[${aliasMime}] target '${canonicalMime}' is not in allowed_inline_audio_mimes`,
      )
    }
    if (aliasMime === canonicalMime) {
      throw new Error(`${sourceLabel}: media.inline_audio_mime_aliases[${aliasMime}] must not alias to itself`)
    }
  }
  assertStringArray(media.allowed_inline_video_mimes, `${sourceLabel}: media.allowed_inline_video_mimes`, {
    allowEmpty: false,
    pattern: VIDEO_MIME_RE,
  })
  for (const capField of [
    'max_inline_media_item_bytes',
    'max_turn_inline_audio_bytes',
    'max_turn_inline_media_bytes',
  ]) {
    const val = media[capField]
    if (!Number.isInteger(val) || val < 1 || val > MAX_REQUEST_MEDIA_BYTES_CAP) {
      throw new Error(`${sourceLabel}: media.${capField} out of range (1..=${MAX_REQUEST_MEDIA_BYTES_CAP})`)
    }
  }
  if (media.max_turn_inline_audio_bytes > media.max_turn_inline_media_bytes) {
    throw new Error(
      `${sourceLabel}: media.max_turn_inline_audio_bytes must not exceed media.max_turn_inline_media_bytes`,
    )
  }
  if (media.max_inline_media_item_bytes > media.max_turn_inline_media_bytes) {
    throw new Error(
      `${sourceLabel}: media.max_inline_media_item_bytes must not exceed media.max_turn_inline_media_bytes`,
    )
  }
  assertStringArray(media.decodable_text_mime_prefixes, `${sourceLabel}: media.decodable_text_mime_prefixes`, {
    allowEmpty: false,
    pattern: MIME_PREFIX_RE,
  })
  assertStringArray(media.decodable_text_exact_mimes, `${sourceLabel}: media.decodable_text_exact_mimes`, {
    allowEmpty: false,
    pattern: MIME_RE,
  })
  assertStringArray(media.decodable_text_app_suffixes, `${sourceLabel}: media.decodable_text_app_suffixes`, {
    allowEmpty: false,
    pattern: MIME_SUFFIX_RE,
  })

  const hygiene = spec.text_hygiene
  if (!hygiene || typeof hygiene !== 'object' || Array.isArray(hygiene)) {
    throw new Error(`${sourceLabel}: text_hygiene must be an object`)
  }
  if (typeof hygiene.escape_slash_in_acp !== 'boolean') {
    throw new Error(`${sourceLabel}: text_hygiene.escape_slash_in_acp must be a boolean`)
  }
}

function readAndValidateFile(filePath) {
  const resolved = path.resolve(filePath)
  const rawBuf = fs.readFileSync(resolved)
  const text = rawBuf.toString('utf8')
  if (text.includes('\r\n')) {
    throw new Error(`${resolved}: must use LF line endings (found CRLF)`)
  }
  if (!text.endsWith('\n')) {
    throw new Error(`${resolved}: must end with a trailing newline`)
  }
  const spec = JSON.parse(text)
  validateAgyAcpSpecObject(spec, resolved)
  return { resolved, rawBuf, spec, sha256: sha256Of(rawBuf) }
}

function parseArgs(argv) {
  const opts = {
    check: false,
    specPath: DEFAULT_SPEC_PATH,
    kernelSpecPath: null,
    syncKernelPath: null,
    fromKernelPath: null,
  }
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i]
    if (arg === '--check') {
      opts.check = true
    } else if (arg === '--spec') {
      opts.specPath = argv[++i]
    } else if (arg === '--kernel-spec') {
      opts.kernelSpecPath = argv[++i]
    } else if (arg === '--sync-kernel') {
      opts.syncKernelPath = argv[++i]
    } else if (arg === '--from-kernel') {
      opts.fromKernelPath = argv[++i]
    } else if (arg === '-h' || arg === '--help') {
      console.log(
        'Usage: node tools/spec/sync-agy-acp-spec.mjs [--check] [--spec <path>] [--kernel-spec <path>] [--sync-kernel <path>] [--from-kernel <path>]',
      )
      process.exit(0)
    } else {
      throw new Error(`Unknown argument: ${arg}`)
    }
  }
  return opts
}

function main() {
  const opts = parseArgs(process.argv.slice(2))

  if (opts.fromKernelPath) {
    const src = readAndValidateFile(opts.fromKernelPath)
    const dest = path.resolve(opts.specPath)
    fs.mkdirSync(path.dirname(dest), { recursive: true })
    fs.writeFileSync(dest, src.rawBuf)
    console.log(`Synced kernel spec -> ${dest} (sha256=${src.sha256}, min_agy=${src.spec.min_agy_version})`)
    return
  }

  const local = readAndValidateFile(opts.specPath)

  if (opts.syncKernelPath) {
    const dest = path.resolve(opts.syncKernelPath)
    fs.mkdirSync(path.dirname(dest), { recursive: true })
    fs.writeFileSync(dest, local.rawBuf)
    console.log(`Synced vm2api spec -> ${dest} (sha256=${local.sha256}, min_agy=${local.spec.min_agy_version})`)
    return
  }

  if (opts.kernelSpecPath) {
    const kernel = readAndValidateFile(opts.kernelSpecPath)
    if (kernel.sha256 !== local.sha256) {
      console.error(`ERROR: agy-acp-spec SHA-256 mismatch!`)
      console.error(`  vm2api (${local.resolved}): ${local.sha256}`)
      console.error(`  kernel (${kernel.resolved}): ${kernel.sha256}`)
      process.exit(1)
    }
    console.log(
      `OK: agy-acp-spec verified & byte-identical (sha256=${local.sha256}, min_agy=${local.spec.min_agy_version}, keys=${local.spec.top_level_fields.allowed_body_keys.length})`,
    )
    return
  }

  console.log(
    `OK: agy-acp-spec schema valid (sha256=${local.sha256}, min_agy=${local.spec.min_agy_version}, policy=${local.spec.limits.prompt_overflow_policy}, keys=${local.spec.top_level_fields.allowed_body_keys.length})`,
  )
}

if (process.argv[1] && path.resolve(process.argv[1]) === __filename) {
  try {
    main()
  } catch (err) {
    console.error(`ERROR: ${err?.message || err}`)
    process.exit(1)
  }
}
