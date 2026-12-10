/**
 * Unified Windows computer identity profile built on top of the native
 * `kin-computer` binary + deterministic device identifier derivation +
 * US 3-region geo fallback (New York / Los Angeles / Oregon).
 *
 * Strategy 2A:
 * - Initial bound IP participates in the computer seed (`envId:ip:v<rev>`).
 * - Routine IP/proxy changes only update egress IP/Geo/timezone via
 *   `syncUnifiedIdentityNetwork` while keeping all hardware fingerprints and
 *   `installation_id` intact.
 * - Explicit fingerprint reset increments `fingerprintRev`, generating a brand
 *   new native Windows hardware profile and `installation_id`.
 */
import crypto from 'node:crypto'
import fs from 'node:fs'
import net from 'node:net'
import path from 'node:path'
import { DEFAULT_TIMEZONE, validTimezone } from '../core/timezone.mjs'
import { atomicWriteJson } from '../vm/vm-file.mjs'
import { isRfc4122Uuid } from './rfc4122-uuid.mjs'
import { ensureComputerDir, readComputerIdentityJson, syncComputerSystemTimezone } from './slot-computer.mjs'
import { MACHINE_ID_RE, STANDARD_LOCALE } from './workstation-fingerprint.mjs'

export const UNIFIED_IDENTITY_SCHEMA_VERSION = 1
export const DEFAULT_UNIFIED_PLATFORM = 'windows'
export const CODEX_DEFAULT_PLATFORM = 'linux'
export const CODEX_MACHINE_ARCH = 'x86_64'
export const CODEX_SUPPORTED_OS_IDS = Object.freeze(['debian', 'ubuntu', 'fedora'])
export const COMPUTER_PROFILE_FILENAME = 'computer-profile.json'

const MAC_RE = /^([0-9a-f]{2}:){5}[0-9a-f]{2}$/
const ISO3166_RE = /^[A-Z]{2}$/
const SAFE_BASENAME_RE = /^[A-Za-z0-9._-]+$/
const MAX_SYSTEM_FILE_BYTES = 64 * 1024
const UUID_V4_RE = /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/i
const CODEX_SEMVER_RE = /^\d{1,10}(?:\.\d{1,10}){0,2}$/
const CODEX_OS_ID_SET = new Set(CODEX_SUPPORTED_OS_IDS)

const CODEX_DISTRO_DEFAULTS = Object.freeze({
  ubuntu: Object.freeze({ name: 'Ubuntu', version_id: '24.04' }),
  debian: Object.freeze({ name: 'Debian GNU/Linux', version_id: '12' }),
  fedora: Object.freeze({ name: 'Fedora Linux', version_id: '41' }),
})

// Exact parity with kin-codex-kernel/crates/identity/src/lib.rs FALLBACK_PROFILES
const CODEX_FALLBACK_LINUX_PROFILES = Object.freeze([
  Object.freeze({ id: 'ubuntu', version_id: '24.04', term: 'xterm-256color' }),
  Object.freeze({ id: 'ubuntu', version_id: '22.04', term: 'xterm-256color' }),
  Object.freeze({ id: 'debian', version_id: '12', term: 'xterm-256color' }),
  Object.freeze({ id: 'fedora', version_id: '41', term: 'xterm-256color' }),
  Object.freeze({ id: 'ubuntu', version_id: '24.04', term: 'tmux-256color' }),
  Object.freeze({ id: 'debian', version_id: '12', term: 'tmux-256color' }),
])

export const FALLBACK_US_GEOS = Object.freeze([
  Object.freeze({
    country: 'United States',
    iso3166: 'US',
    region: 'New York',
    region_code: 'NY',
    city: 'New York',
    timezone: 'America/New_York',
    locale: 'en-US',
  }),
  Object.freeze({
    country: 'United States',
    iso3166: 'US',
    region: 'California',
    region_code: 'CA',
    city: 'Los Angeles',
    timezone: 'America/Los_Angeles',
    locale: 'en-US',
  }),
  Object.freeze({
    country: 'United States',
    iso3166: 'US',
    region: 'Oregon',
    region_code: 'OR',
    city: 'Portland',
    timezone: 'America/Los_Angeles',
    locale: 'en-US',
  }),
])

const COUNTRY_DEFAULT_LOCALE = Object.freeze({
  US: 'en-US',
  GB: 'en-GB',
  UK: 'en-GB',
  CA: 'en-CA',
  AU: 'en-AU',
  NZ: 'en-NZ',
  SG: 'en-SG',
  IE: 'en-IE',
  JP: 'ja-JP',
  KR: 'ko-KR',
  DE: 'de-DE',
  FR: 'fr-FR',
  NL: 'nl-NL',
  ES: 'es-ES',
  IT: 'it-IT',
  BR: 'pt-BR',
  TW: 'zh-TW',
  HK: 'zh-HK',
  CN: 'zh-CN',
})

const COUNTRY_DEFAULT_TIMEZONE = Object.freeze({
  US: 'America/Los_Angeles',
  GB: 'Europe/London',
  UK: 'Europe/London',
  CA: 'America/Toronto',
  AU: 'Australia/Sydney',
  NZ: 'Pacific/Auckland',
  SG: 'Asia/Singapore',
  IE: 'Europe/Dublin',
  JP: 'Asia/Tokyo',
  KR: 'Asia/Seoul',
  DE: 'Europe/Berlin',
  FR: 'Europe/Paris',
  NL: 'Europe/Amsterdam',
  ES: 'Europe/Madrid',
  IT: 'Europe/Rome',
  BR: 'America/Sao_Paulo',
  TW: 'Asia/Taipei',
  HK: 'Asia/Hong_Kong',
  CN: 'Asia/Shanghai',
})

const US_REGION_TO_CODE = Object.freeze({
  'new york': 'NY',
  california: 'CA',
  oregon: 'OR',
  washington: 'WA',
  texas: 'TX',
  florida: 'FL',
  illinois: 'IL',
  virginia: 'VA',
  'new jersey': 'NJ',
  massachusetts: 'MA',
  georgia: 'GA',
  arizona: 'AZ',
  colorado: 'CO',
  nevada: 'NV',
})

function cleanText(value) {
  const s = String(value ?? '').trim()
  return s || null
}

function normalizeProvider(provider) {
  const key = String(provider ?? '')
    .trim()
    .toLowerCase()
  if (key === 'codex' || key === 'openai') return 'codex'
  return 'gemini'
}

function isUuidV4(value) {
  const s = String(value ?? '').trim()
  return Boolean(s && UUID_V4_RE.test(s))
}

function resolvePreservedInstallationId(preserveInstallationId) {
  if (preserveInstallationId == null) return null
  const trimmed = String(preserveInstallationId).trim()
  if (!trimmed) return null
  if (!isUuidV4(trimmed)) {
    throw new Error(`preserveInstallationId must be a valid UUIDv4: ${preserveInstallationId}`)
  }
  return trimmed.toLowerCase()
}

function stripQuotes(value) {
  return String(value ?? '')
    .trim()
    .replace(/^["']+|["']+$/g, '')
    .trim()
}

function normalizeCodexSemanticVersion(raw) {
  const cleaned = stripQuotes(raw)
  if (!cleaned || !CODEX_SEMVER_RE.test(cleaned)) return null
  return cleaned
}

function extractNumericVersionFromText(raw) {
  const text = stripQuotes(raw)
  if (!text) return null
  const match = text.match(/\b(\d{1,4}(?:\.\d{1,4}){0,2})\b/)
  return match && CODEX_SEMVER_RE.test(match[1]) ? match[1] : null
}

function sanitizeCodexTerm(raw) {
  const cleaned = stripQuotes(raw)
  if (!cleaned) return null
  const sanitized = cleaned.replace(/[^A-Za-z0-9._/-]/g, '_').slice(0, 64)
  return sanitized || null
}

function pickCodexFallbackProfile(seed) {
  const key = String(seed ?? '').trim() || 'default'
  const digest = crypto.createHash('sha256').update(key).digest()
  return CODEX_FALLBACK_LINUX_PROFILES[digest[0] % CODEX_FALLBACK_LINUX_PROFILES.length]
}

function inferCodexDistroId(rawId, ...nameCandidates) {
  const id = stripQuotes(rawId).toLowerCase()
  if (CODEX_OS_ID_SET.has(id)) return id
  for (const candidate of nameCandidates) {
    const text = stripQuotes(candidate).toLowerCase()
    if (!text) continue
    if (/\bubuntu\b/.test(text)) return 'ubuntu'
    if (/\bdebian\b/.test(text)) return 'debian'
    if (/\bfedora\b/.test(text)) return 'fedora'
  }
  return null
}

function normalizeCodexLinuxRelease({ osRelease, osId, osName, osVersion, term, seed } = {}) {
  const rel = osRelease && typeof osRelease === 'object' && !Array.isArray(osRelease) ? osRelease : {}
  const fallback = pickCodexFallbackProfile(seed)
  const matchedId = inferCodexDistroId(rel.id ?? osId, rel.name, rel.pretty_name, osName)
  let id
  let version_id
  let resolvedName
  if (matchedId) {
    id = matchedId
    version_id =
      normalizeCodexSemanticVersion(rel.version_id) ||
      normalizeCodexSemanticVersion(osVersion) ||
      extractNumericVersionFromText(rel.pretty_name) ||
      extractNumericVersionFromText(osName) ||
      CODEX_DISTRO_DEFAULTS[matchedId].version_id
    const candidateName = cleanText(rel.name || osName)
    resolvedName =
      candidateName && !/windows|macos|darwin/i.test(candidateName)
        ? candidateName
        : CODEX_DISTRO_DEFAULTS[matchedId].name
  } else {
    id = fallback.id
    version_id = fallback.version_id
    resolvedName = CODEX_DISTRO_DEFAULTS[id].name
  }
  const resolvedTerm = sanitizeCodexTerm(term) || fallback.term
  return {
    os_id: id,
    os_name: resolvedName,
    os_version: version_id,
    os_release: { id, version_id },
    machine: CODEX_MACHINE_ARCH,
    term: resolvedTerm,
  }
}

function normalizeIp(value) {
  const s = String(value ?? '').trim()
  if (!s) return null
  if (net.isIP(s)) return s
  // Strip optional IPv6 brackets `[::1]`
  if (s.startsWith('[') && s.endsWith(']')) {
    const unwrapped = s.slice(1, -1)
    if (net.isIP(unwrapped)) return unwrapped
  }
  return s
}

function normalizeIso3166(value, countryName) {
  const raw = String(value ?? '')
    .trim()
    .toUpperCase()
  if (ISO3166_RE.test(raw)) return raw === 'UK' ? 'GB' : raw
  const countryLower = String(countryName ?? '')
    .trim()
    .toLowerCase()
  if (countryLower === 'united states' || countryLower === 'united states of america' || countryLower === 'usa') {
    return 'US'
  }
  return null
}

function normalizeBcp47Locale(value, iso3166) {
  const raw = String(value ?? '').trim()
  if (raw) {
    // Convert POSIX `en_US.UTF-8` -> `en-US`
    const stripped = raw.split('.')[0].split('@')[0].replace(/_/g, '-')
    const parts = stripped.split('-').filter(Boolean)
    if (parts.length >= 2 && /^[a-z]{2,3}$/i.test(parts[0]) && /^[a-z]{2}$/i.test(parts[1])) {
      return `${parts[0].toLowerCase()}-${parts[1].toUpperCase()}`
    }
    if (parts.length === 1 && /^[a-z]{2,3}$/i.test(parts[0])) {
      return parts[0].toLowerCase()
    }
  }
  if (iso3166 && COUNTRY_DEFAULT_LOCALE[iso3166]) return COUNTRY_DEFAULT_LOCALE[iso3166]
  return 'en-US'
}

/** Convert BCP-47 (`en-US`) or POSIX locale string to POSIX UTF-8 form (`en_US.UTF-8`). */
export function toPosixLocale(locale) {
  const raw = String(locale ?? '').trim()
  if (!raw) return STANDARD_LOCALE
  const base = raw.split('.')[0].split('@')[0].replace(/-/g, '_')
  const parts = base.split('_').filter(Boolean)
  if (parts.length >= 2 && /^[a-z]{2,3}$/i.test(parts[0]) && /^[a-z]{2}$/i.test(parts[1])) {
    return `${parts[0].toLowerCase()}_${parts[1].toUpperCase()}.UTF-8`
  }
  return STANDARD_LOCALE
}

function inferUsRegionCode(region, explicitCode) {
  const code = cleanText(explicitCode)
  if (code) return code.toUpperCase()
  const key = String(region ?? '')
    .trim()
    .toLowerCase()
  return key && US_REGION_TO_CODE[key] ? US_REGION_TO_CODE[key] : null
}

function inferFallbackTimezoneForCandidate({ iso3166, region, city }) {
  const regionKey = String(region ?? '')
    .trim()
    .toLowerCase()
  const cityKey = String(city ?? '')
    .trim()
    .toLowerCase()
  for (const preset of FALLBACK_US_GEOS) {
    if (
      (regionKey && preset.region.toLowerCase() === regionKey) ||
      (cityKey && preset.city.toLowerCase() === cityKey)
    ) {
      return preset.timezone
    }
  }
  if (iso3166 && COUNTRY_DEFAULT_TIMEZONE[iso3166]) return COUNTRY_DEFAULT_TIMEZONE[iso3166]
  return DEFAULT_TIMEZONE
}

function normalizeGeoCandidate(raw, source) {
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) return null
  const country = cleanText(raw.country || raw.country_name)
  const iso3166 = normalizeIso3166(raw.iso3166 || raw.country_code || raw.countryCode, country)
  const region = cleanText(raw.region || raw.regionName || raw.region_name)
  const regionCode =
    iso3166 === 'US'
      ? inferUsRegionCode(region, raw.region_code || raw.regionCode)
      : cleanText(raw.region_code || raw.regionCode)
  const city = cleanText(raw.city)
  const tz = validTimezone(raw.timezone || raw.time_zone || raw.timeZone)
  const hasLocation = Boolean(country || iso3166 || region || city || tz)
  if (!hasLocation) return null

  const resolvedCountry = country || (iso3166 === 'US' ? 'United States' : null)
  const resolvedTimezone = tz || inferFallbackTimezoneForCandidate({ iso3166, region, city })
  const locale = normalizeBcp47Locale(raw.locale, iso3166)
  return {
    country: resolvedCountry,
    iso3166,
    region,
    region_code: regionCode,
    city,
    timezone: resolvedTimezone,
    locale,
    source,
  }
}

function pickFallbackGeo({ fallbackSeed, randomFn } = {}) {
  let idx
  if (typeof randomFn === 'function') {
    const sample = Number(randomFn())
    const clamped = Number.isFinite(sample) ? Math.min(Math.max(sample, 0), 0.999999999) : 0
    idx = Math.floor(clamped * FALLBACK_US_GEOS.length)
  } else if (fallbackSeed != null && String(fallbackSeed).trim() !== '') {
    const hash = crypto
      .createHash('sha256')
      .update(`kin-geo-fallback-v1:${String(fallbackSeed).trim()}`)
      .digest()
    idx = hash.readUInt32BE(0) % FALLBACK_US_GEOS.length
  } else {
    idx = crypto.randomInt(0, FALLBACK_US_GEOS.length)
  }
  return {
    ...FALLBACK_US_GEOS[idx],
    source: 'fallback_random',
  }
}

/**
 * Resolve effective Geo profile with priority:
 *   1) `explicitGeo` (user-provided)
 *   2) `proxyGeo` (measured via proxy-geo/proxy-pool)
 *   3) random US fallback from `FALLBACK_US_GEOS` (NY / LA / OR)
 */
export function resolveGeoProfile({ proxyGeo, explicitGeo, fallbackSeed, randomFn } = {}) {
  const fromExplicit = normalizeGeoCandidate(explicitGeo, 'explicit')
  if (fromExplicit) return fromExplicit

  const fromProxy = normalizeGeoCandidate(proxyGeo, 'proxy_geo')
  if (fromProxy) return fromProxy

  return pickFallbackGeo({ fallbackSeed, randomFn })
}

/**
 * Build the Strategy 2A deterministic computer seed:
 * initial bound IP participates in seed; IP rotation does not change seed;
 * explicit fingerprint reset increments `fingerprintRev`.
 */
export function buildComputerSeed(envId, initialIp, fingerprintRev = 1) {
  const cleanEnvId = String(envId ?? '').trim()
  if (!cleanEnvId) throw new Error('envId required')
  const cleanIp = normalizeIp(initialIp) || 'noip'
  const parsedRev = Number(fingerprintRev)
  const rev = Number.isInteger(parsedRev) && parsedRev >= 1 ? parsedRev : 1
  return `${cleanEnvId}:${cleanIp}:v${rev}`
}

function formatUuid36FromHex(hex32) {
  return `${hex32.slice(0, 8)}-${hex32.slice(8, 12)}-${hex32.slice(12, 16)}-${hex32.slice(16, 20)}-${hex32.slice(20, 32)}`
}

function formatDeterministicUuidV4(bytes32) {
  const bytes = Buffer.from(bytes32.subarray(0, 16))
  bytes[6] = (bytes[6] & 0x0f) | 0x40
  bytes[8] = (bytes[8] & 0x3f) | 0x80
  return formatUuid36FromHex(bytes.toString('hex'))
}

/**
 * Deterministically derive device & telemetry identifiers from a native
 * `kin-computer` `identity.json` document.
 */
export function deriveDeviceIdentifiers({
  seedId,
  identityJson,
  fallbackMac = '',
  provider = 'gemini',
  platform = null,
  preserveInstallationId = null,
  term = null,
} = {}) {
  const cleanSeedId = String(seedId ?? '').trim()
  if (!cleanSeedId) throw new Error('seedId required for device identifier derivation')
  if (!identityJson || typeof identityJson !== 'object' || Array.isArray(identityJson)) {
    throw new Error('identityJson object required')
  }
  const normalizedProvider = normalizeProvider(provider)
  const isCodex = normalizedProvider === 'codex'
  const preservedInstallId = resolvePreservedInstallationId(preserveInstallationId)

  const hw = identityJson.hardware && typeof identityJson.hardware === 'object' ? identityJson.hardware : {}
  const hardware_uuid = String(identityJson.uuid || hw.hardware_uuid || '')
    .trim()
    .toLowerCase()
  if (!isRfc4122Uuid(hardware_uuid)) {
    throw new Error('invalid or missing hardware_uuid in identity.json')
  }
  const mac_address = String(hw.en0_mac || identityJson.mac || fallbackMac || '')
    .trim()
    .toLowerCase()
  if (!MAC_RE.test(mac_address)) {
    throw new Error('invalid or missing mac_address in identity.json')
  }
  const machine_id = String(identityJson.machine_id || '')
    .trim()
    .toLowerCase()
  if (!MACHINE_ID_RE.test(machine_id)) {
    throw new Error('invalid or missing machine_id in identity.json')
  }
  const hostname = String(identityJson.hostname || '').trim()
  if (!hostname) {
    throw new Error('missing hostname in identity.json')
  }

  const sys_serial = String(hw.serial_number_12 || '').trim()
  const board_serial = String(hw.mlb_serial_17 || '').trim()
  const source_profile = String(identityJson.source_profile || '').trim()

  const hwHmacHex = crypto
    .createHmac('sha256', 'kin-hw-id-v1')
    .update(`${hardware_uuid}|${sys_serial}|${board_serial}|${mac_address}`)
    .digest('hex')
  const hardware_identifier = formatUuid36FromHex(hwHmacHex.slice(0, 32))

  const device_fingerprint = crypto
    .createHash('sha256')
    .update(
      `kin-dev-fp-v1|${[hardware_uuid, machine_id, mac_address, sys_serial, board_serial, source_profile].join('|')}`,
    )
    .digest('hex')

  const installHmac = crypto
    .createHmac('sha256', 'kin-install-id-v1')
    .update(`${cleanSeedId}|${hardware_uuid}`)
    .digest()
  const installation_id = preservedInstallId || formatDeterministicUuidV4(installHmac)

  const osRelease =
    identityJson.os_release && typeof identityJson.os_release === 'object' ? identityJson.os_release : {}

  const common = {
    hardware_uuid,
    mac_address,
    machine_id,
    hostname,
    hardware_identifier,
    device_fingerprint,
    installation_id,
    source_profile,
    sys_vendor: String(hw.sys_vendor || '').trim(),
    product_name: String(hw.model_identifier || hw.marketing_name || '').trim(),
    cpu_brand: String(hw.cpu_brand || identityJson.cpu_model_id || '').trim(),
  }

  if (isCodex) {
    const codexLinux = normalizeCodexLinuxRelease({
      osRelease,
      term,
      seed: installation_id,
    })
    const kernelProfile =
      identityJson.kernel_profile && typeof identityJson.kernel_profile === 'object' ? identityJson.kernel_profile : {}
    const os_build = cleanText(osRelease.version_codename) || cleanText(kernelProfile.release) || ''
    return {
      ...common,
      os_id: codexLinux.os_id,
      os_name: codexLinux.os_name,
      os_version: codexLinux.os_version,
      os_build,
      os_release: codexLinux.os_release,
      machine: codexLinux.machine,
      term: codexLinux.term,
    }
  }

  const effectivePlatform = String(platform || DEFAULT_UNIFIED_PLATFORM)
    .trim()
    .toLowerCase()
  const isLinux = effectivePlatform === 'linux'

  return {
    ...common,
    clearcut_device_id: installation_id,
    os_name: String(osRelease.name || (isLinux ? 'Debian GNU/Linux' : 'Microsoft Windows 11 Pro')).trim(),
    os_version: String(osRelease.version_id || (isLinux ? '12' : '23H2')).trim(),
    os_build: String(osRelease.version_codename || (isLinux ? 'bookworm' : '22631')).trim(),
  }
}

function readSmallTextFile(filePath) {
  try {
    const st = fs.lstatSync(filePath)
    if (!st.isFile() || st.isSymbolicLink() || st.size > MAX_SYSTEM_FILE_BYTES) return null
    return fs.readFileSync(filePath, 'utf8')
  } catch {
    return null
  }
}

function readFlatTextDir(dirPath) {
  const out = {}
  let entries
  try {
    entries = fs.readdirSync(dirPath)
  } catch {
    return out
  }
  for (const name of entries.sort()) {
    if (!SAFE_BASENAME_RE.test(name) || name === '.' || name === '..') continue
    const text = readSmallTextFile(path.join(dirPath, name))
    if (text != null) out[name] = text.trim()
  }
  return out
}

/**
 * Collect lightweight text system files from a `kin-computer` output directory
 * for cross-process materialization (e.g. `gemini-host.py`).
 */
export function collectComputerSystemFiles(computerDir, { timezone, locale } = {}) {
  const etcDir = path.join(computerDir, 'system', 'etc')
  const dmiDir = path.join(computerDir, 'system', 'dmi', 'id')
  const hwDir = path.join(computerDir, 'system', 'hardware')

  const hostname = (readSmallTextFile(path.join(etcDir, 'hostname')) || '').trim()
  const machine_id = (readSmallTextFile(path.join(etcDir, 'machine-id')) || '').trim().toLowerCase()
  const diskTz = (readSmallTextFile(path.join(etcDir, 'timezone')) || '').trim()
  const resolvedTz = validTimezone(timezone) || validTimezone(diskTz) || DEFAULT_TIMEZONE
  const resolvedLocale = toPosixLocale(locale)
  const os_release = readSmallTextFile(path.join(etcDir, 'os-release')) || ''
  const kin_computer = readSmallTextFile(path.join(etcDir, 'kin-computer')) || ''
  const dmi = readFlatTextDir(dmiDir)
  const hardware = readFlatTextDir(hwDir)

  return {
    hostname,
    machine_id,
    timezone: resolvedTz,
    locale: resolvedLocale,
    os_release,
    kin_computer,
    dmi,
    hardware,
  }
}

function normalizeTelemetryMode(mode) {
  const key = String(mode ?? 'inherit')
    .trim()
    .toLowerCase()
  if (key === 'enabled' || key === 'on' || key === 'true') return 'enabled'
  if (key === 'disabled' || key === 'off' || key === 'false') return 'disabled'
  return 'inherit'
}

function normalizeAccountMeta(account = {}, provider = 'gemini') {
  const src = account && typeof account === 'object' && !Array.isArray(account) ? account : {}
  if (provider === 'codex') {
    return {
      email: cleanText(src.email || src.principal_email),
      chatgpt_account_id: cleanText(src.chatgpt_account_id || src.account_id),
    }
  }
  return {
    principal_email: cleanText(src.principal_email || src.email),
    oauth_client_id: cleanText(src.oauth_client_id),
    tos_accepted: typeof src.tos_accepted === 'boolean' ? src.tos_accepted : null,
    is_gcp_tos: typeof src.is_gcp_tos === 'boolean' ? src.is_gcp_tos : null,
    has_firebase_id_token: Boolean(src.has_firebase_id_token || src.firebase_id_token),
  }
}

/** Read `<computerDir>/computer-profile.json` safely (`null` when missing/invalid). */
export function readComputerProfile(computerDir) {
  if (!computerDir) return null
  const filePath = path.join(computerDir, COMPUTER_PROFILE_FILENAME)
  try {
    if (!fs.existsSync(filePath)) return null
    const parsed = JSON.parse(fs.readFileSync(filePath, 'utf8'))
    return parsed && typeof parsed === 'object' && !Array.isArray(parsed) ? parsed : null
  } catch {
    return null
  }
}

/**
 * Create (or reuse for the exact same `seedId`) a unified native computer
 * identity profile and persist `<outDir>/computer-profile.json`.
 *
 * - Default (`provider: 'gemini'`): Windows profile (`DEFAULT_UNIFIED_PLATFORM`)
 *   with Clearcut / Google metadata.
 * - `provider: 'codex'`: Linux x86_64 profile (`CODEX_DEFAULT_PLATFORM`) with
 *   `os_release` strictly normalized for `kin-codex-kernel` (`debian` / `ubuntu`
 *   / `fedora` + `x86_64`), optional `preserveInstallationId` (UUIDv4) for
 *   slot migration, and no Google/AGY-specific defaults.
 */
export function createUnifiedComputerIdentity({
  projectRoot,
  envId,
  outDir,
  provider = 'gemini',
  preserveInstallationId = null,
  term = null,
  boundIp = null,
  requestIp = null,
  proxyGeo = null,
  explicitGeo = null,
  fingerprintRev = 1,
  telemetryEnabled,
  telemetryMode = 'inherit',
  account = {},
  platform,
  runtime = 'docker',
  fallbackSeed,
  randomFn,
  force = false,
  zoneinfoRoot,
} = {}) {
  const cleanEnvId = String(envId ?? '').trim()
  if (!cleanEnvId) throw new Error('envId required')
  const resolvedOutDir =
    String(outDir ?? '').trim() || (projectRoot ? path.join(projectRoot, 'data', 'computers', cleanEnvId) : '')
  if (!resolvedOutDir) throw new Error('outDir or projectRoot required')

  const normalizedProvider = normalizeProvider(provider)
  const isCodex = normalizedProvider === 'codex'
  const preservedInstallId = resolvePreservedInstallationId(preserveInstallationId)
  const effectiveTelemetry = typeof telemetryEnabled === 'boolean' ? telemetryEnabled : !isCodex

  const defaultPlatform = isCodex ? CODEX_DEFAULT_PLATFORM : DEFAULT_UNIFIED_PLATFORM
  const normalizedPlatform = String(platform || defaultPlatform)
    .trim()
    .toLowerCase()
  const parsedRev = Number(fingerprintRev)
  const rev = Number.isInteger(parsedRev) && parsedRev >= 1 ? parsedRev : 1
  const initialIp = normalizeIp(boundIp) || normalizeIp(requestIp) || normalizeIp(proxyGeo?.ip) || null
  const effectiveRequestIp = normalizeIp(requestIp) || normalizeIp(proxyGeo?.ip) || initialIp
  const seedId = buildComputerSeed(cleanEnvId, initialIp, rev)

  const geo = resolveGeoProfile({ proxyGeo, explicitGeo, fallbackSeed, randomFn })
  const posixLocale = toPosixLocale(geo.locale)

  const prevProfile = readComputerProfile(resolvedOutDir)
  const prevIdentity = readComputerIdentityJson(resolvedOutDir)
  const prevProvider = prevProfile?.provider ? normalizeProvider(prevProfile.provider) : 'gemini'
  const seedChanged = Boolean(
    (prevProfile && prevProfile.seed_id && prevProfile.seed_id !== seedId) ||
      (prevIdentity && prevIdentity.vm_id && prevIdentity.vm_id !== seedId) ||
      (prevProfile && prevProfile.platform && prevProfile.platform !== normalizedPlatform) ||
      (prevProfile && prevProvider !== normalizedProvider),
  )
  const shouldForce = Boolean(force || seedChanged)

  const computer = ensureComputerDir({
    projectRoot,
    seedId,
    outDir: resolvedOutDir,
    runtime,
    os: normalizedPlatform,
    tz: geo.timezone,
    locale: posixLocale,
    telemetry: effectiveTelemetry ? 'on' : 'off',
    force: shouldForce,
  })

  syncComputerSystemTimezone(resolvedOutDir, geo.timezone, { zoneinfoRoot })

  const identityJson = readComputerIdentityJson(resolvedOutDir)
  if (!identityJson) {
    throw new Error(`missing identity.json in computer directory: ${resolvedOutDir}`)
  }
  const effectivePreserveInstallId =
    preservedInstallId ||
    (!shouldForce && prevProfile?.seed_id === seedId && isUuidV4(prevProfile?.device?.installation_id)
      ? prevProfile.device.installation_id.toLowerCase()
      : null)

  const deviceIds = deriveDeviceIdentifiers({
    seedId,
    identityJson,
    fallbackMac: computer.mac,
    provider: normalizedProvider,
    platform: normalizedPlatform,
    preserveInstallationId: effectivePreserveInstallId,
    term,
  })

  const now = new Date().toISOString()
  const profile = {
    schema_version: UNIFIED_IDENTITY_SCHEMA_VERSION,
    ...(isCodex ? { provider: 'codex' } : {}),
    platform: normalizedPlatform,
    env_id: cleanEnvId,
    seed_id: seedId,
    fingerprint_rev: rev,
    created_at:
      !shouldForce && prevProfile?.seed_id === seedId && prevProfile?.created_at ? prevProfile.created_at : now,
    updated_at: now,
    egress: {
      bound_ip: initialIp,
      request_ip_address: effectiveRequestIp,
      ...(isCodex
        ? {}
        : {
            use_client_ip_as_quota_user: true,
            block_in_embargoed_countries: false,
          }),
      geo,
    },
    device: {
      ...deviceIds,
      platform: normalizedPlatform,
      locale: geo.locale,
      posix_locale: posixLocale,
      timezone: geo.timezone,
    },
    account: normalizeAccountMeta(account, normalizedProvider),
    telemetry: {
      enabled: Boolean(effectiveTelemetry),
      mode: normalizeTelemetryMode(telemetryMode),
      ...(isCodex ? {} : { clearcut_per_device_sampling: true }),
    },
  }

  const profilePath = path.join(resolvedOutDir, COMPUTER_PROFILE_FILENAME)
  atomicWriteJson(profilePath, `${JSON.stringify(profile, null, 2)}\n`, { mode: 0o644 })
  const systemFiles = collectComputerSystemFiles(resolvedOutDir, {
    timezone: geo.timezone,
    locale: posixLocale,
  })

  return {
    profile,
    computerDir: resolvedOutDir,
    profilePath,
    systemFiles,
    created: Boolean(computer.created),
  }
}

/**
 * Pure derivation of Rust `kin-codex-kernel` identity fields from a unified
 * `computer-profile.json` object (with optional fallback overrides).
 *
 * Guarantees:
 * - `deviceId`: UUIDv4 from `computerProfile.device.installation_id` (SSOT for
 *   OAuth `surface_stable_id` & kernel `device_id`), falling back to
 *   `fallbackOpts.installationId` (validated UUID) or `null`.
 * - `clientEnvironment`: `{ os_release: { id, version_id }, machine: 'x86_64', term }`
 *   strictly accepted by `kin-codex-kernel/crates/identity/src/lib.rs`
 *   (`debian` / `ubuntu` / `fedora` + 1–3 numeric `version_id` + `x86_64`).
 * - `telemetryRuntime`: `{ runtime_os: 'linux', runtime_os_version, runtime_arch: 'x86_64' }`.
 */
export function deriveCodexIdentityFromComputerProfile(computerProfile, fallbackOpts = {}) {
  const profile =
    computerProfile && typeof computerProfile === 'object' && !Array.isArray(computerProfile) ? computerProfile : null
  const fallback = fallbackOpts && typeof fallbackOpts === 'object' && !Array.isArray(fallbackOpts) ? fallbackOpts : {}
  const dev =
    profile?.device && typeof profile.device === 'object' && !Array.isArray(profile.device) ? profile.device : {}

  const profileInstallId = cleanText(dev.installation_id)
  const fallbackInstallId = cleanText(
    fallback.installationId ?? fallback.installation_id ?? fallback.deviceId ?? fallback.device_id,
  )
  let deviceId = null
  if (isUuidV4(profileInstallId)) {
    deviceId = profileInstallId.toLowerCase()
  } else if (isUuidV4(fallbackInstallId)) {
    deviceId = fallbackInstallId.toLowerCase()
  } else if (profileInstallId && isRfc4122Uuid(profileInstallId)) {
    deviceId = profileInstallId.toLowerCase()
  } else if (fallbackInstallId && isRfc4122Uuid(fallbackInstallId)) {
    deviceId = fallbackInstallId.toLowerCase()
  }

  const seed =
    deviceId ||
    cleanText(profile?.seed_id) ||
    cleanText(profile?.env_id) ||
    cleanText(fallback.seedId ?? fallback.envId ?? fallback.vmId) ||
    'default'

  const normalized = normalizeCodexLinuxRelease({
    osRelease: dev.os_release ?? fallback.osRelease ?? fallback.os_release,
    osId: dev.os_id ?? fallback.osId ?? fallback.os_id,
    osName: dev.os_name ?? fallback.osName ?? fallback.os_name,
    osVersion: dev.os_version ?? fallback.osVersion ?? fallback.os_version,
    term: dev.term ?? fallback.term,
    seed,
  })

  return {
    deviceId,
    clientEnvironment: {
      os_release: {
        id: normalized.os_release.id,
        version_id: normalized.os_release.version_id,
      },
      machine: CODEX_MACHINE_ARCH,
      term: normalized.term,
    },
    telemetryRuntime: {
      runtime_os: 'linux',
      runtime_os_version: normalized.os_release.version_id,
      runtime_arch: CODEX_MACHINE_ARCH,
    },
  }
}

/**
 * Strategy 2A network sync on IP/proxy change:
 * updates ONLY `egress.request_ip_address`, `egress.geo`, `timezone` / `localtime`,
 * and `computer-profile.json`. NEVER alters `device.*` fingerprints or `installation_id`.
 */
export function syncUnifiedIdentityNetwork({
  computerDir,
  existingProfile,
  requestIp = null,
  proxyGeo = null,
  explicitGeo = null,
  fallbackSeed,
  randomFn,
  zoneinfoRoot,
  persist = true,
} = {}) {
  const baseProfile =
    existingProfile && typeof existingProfile === 'object' ? existingProfile : readComputerProfile(computerDir)
  if (!baseProfile || typeof baseProfile !== 'object') {
    throw new Error('existingProfile or computerDir with computer-profile.json required')
  }

  const nextExplicit = normalizeGeoCandidate(explicitGeo, 'explicit')
  const nextProxy = normalizeGeoCandidate(proxyGeo, 'proxy_geo')
  let nextGeo = nextExplicit || nextProxy
  if (!nextGeo) {
    const prevGeo = baseProfile.egress?.geo
    const prevTz = validTimezone(prevGeo?.timezone)
    if (prevGeo && typeof prevGeo === 'object' && prevTz) {
      nextGeo = {
        country: cleanText(prevGeo.country),
        iso3166: normalizeIso3166(prevGeo.iso3166, prevGeo.country),
        region: cleanText(prevGeo.region),
        region_code: cleanText(prevGeo.region_code),
        city: cleanText(prevGeo.city),
        timezone: prevTz,
        locale: normalizeBcp47Locale(prevGeo.locale, prevGeo.iso3166),
        source: cleanText(prevGeo.source) || 'fallback_random',
      }
    } else {
      nextGeo = pickFallbackGeo({ fallbackSeed, randomFn })
    }
  }

  const nextRequestIp =
    normalizeIp(requestIp) ||
    normalizeIp(proxyGeo?.ip) ||
    normalizeIp(baseProfile.egress?.request_ip_address) ||
    normalizeIp(baseProfile.egress?.bound_ip) ||
    null
  const nextPosixLocale = toPosixLocale(nextGeo.locale)

  const isCodex = normalizeProvider(baseProfile.provider) === 'codex'
  const nextProfile = {
    ...baseProfile,
    updated_at: new Date().toISOString(),
    egress: {
      ...(baseProfile.egress && typeof baseProfile.egress === 'object' ? baseProfile.egress : {}),
      bound_ip: baseProfile.egress?.bound_ip ?? null,
      request_ip_address: nextRequestIp,
      ...(isCodex
        ? {}
        : {
            use_client_ip_as_quota_user:
              typeof baseProfile.egress?.use_client_ip_as_quota_user === 'boolean'
                ? baseProfile.egress.use_client_ip_as_quota_user
                : true,
            block_in_embargoed_countries:
              typeof baseProfile.egress?.block_in_embargoed_countries === 'boolean'
                ? baseProfile.egress.block_in_embargoed_countries
                : false,
          }),
      geo: nextGeo,
    },
    device: {
      ...(baseProfile.device && typeof baseProfile.device === 'object' ? baseProfile.device : {}),
      timezone: nextGeo.timezone,
      locale: nextGeo.locale,
      posix_locale: nextPosixLocale,
    },
  }

  let timezoneSync = null
  let profilePath = null
  let systemFiles = null
  if (computerDir && persist) {
    timezoneSync = syncComputerSystemTimezone(computerDir, nextGeo.timezone, { zoneinfoRoot })
    profilePath = path.join(computerDir, COMPUTER_PROFILE_FILENAME)
    fs.mkdirSync(computerDir, { recursive: true, mode: 0o755 })
    atomicWriteJson(profilePath, `${JSON.stringify(nextProfile, null, 2)}\n`, { mode: 0o644 })
    systemFiles = collectComputerSystemFiles(computerDir, {
      timezone: nextGeo.timezone,
      locale: nextPosixLocale,
    })
  } else if (computerDir) {
    systemFiles = collectComputerSystemFiles(computerDir, {
      timezone: nextGeo.timezone,
      locale: nextPosixLocale,
    })
  } else {
    systemFiles = {
      hostname: String(nextProfile.device?.hostname || ''),
      machine_id: String(nextProfile.device?.machine_id || ''),
      timezone: nextGeo.timezone,
      locale: nextPosixLocale,
      os_release: '',
      kin_computer: '',
      dmi: {},
      hardware: {},
    }
  }

  return {
    profile: nextProfile,
    computerDir: computerDir || null,
    profilePath,
    systemFiles,
    timezoneSync,
  }
}

/**
 * Extract proxy geo metadata and exit IP from a proxyPool row or vm.proxy record.
 * Supports both nested `geo` objects and flat `geo_*` columns persisted in SQLite/state.
 */
export function resolveProxyGeoAndIp(proxyPool, proxyId, fallbackProxy = null) {
  const id = String(proxyId || fallbackProxy?.id || '').trim()
  const row = id ? proxyPool?.snapshot?.()?.proxies?.find((p) => p.id === id) || null : null
  const src = row || (fallbackProxy && typeof fallbackProxy === 'object' ? fallbackProxy : null)
  const flatGeo =
    src && (src.geo_country_code || src.geo_country || src.geo_timezone || src.geo_city || src.geo_ip)
      ? {
          ip: src.geo_ip || null,
          country: src.geo_country || null,
          iso3166: src.geo_country_code || null,
          country_code: src.geo_country_code || null,
          region: src.geo_region || null,
          city: src.geo_city || null,
          timezone: src.geo_timezone || null,
        }
      : null
  const nestedGeo =
    row?.geo && typeof row.geo === 'object'
      ? row.geo
      : fallbackProxy?.geo && typeof fallbackProxy.geo === 'object'
        ? fallbackProxy.geo
        : null
  const proxyGeo = nestedGeo || flatGeo
  const rawHost = String(row?.host || fallbackProxy?.host || '').trim()
  const hostIp =
    rawHost && /^[\da-f:.]+$/i.test(rawHost) && (rawHost.includes('.') || rawHost.includes(':')) ? rawHost : null
  const ip =
    proxyGeo?.ip ||
    row?.geo_ip ||
    row?.exit_ip ||
    row?.ip ||
    fallbackProxy?.geo_ip ||
    fallbackProxy?.exit_ip ||
    fallbackProxy?.ip ||
    hostIp ||
    null
  return { proxyGeo, ip: ip ? String(ip).trim() : null, row }
}

/**
 * Strict allowlist view of a computer profile for panel/API responses.
 * Guaranteed never to include any raw token or secret material.
 */
export function sanitizeComputerProfileForApi(profile) {
  if (!profile || typeof profile !== 'object' || Array.isArray(profile)) return null
  const isCodex = normalizeProvider(profile.provider) === 'codex'
  const egress = profile.egress && typeof profile.egress === 'object' ? profile.egress : {}
  const geo = egress.geo && typeof egress.geo === 'object' ? egress.geo : null
  const device = profile.device && typeof profile.device === 'object' ? profile.device : {}
  const account = profile.account && typeof profile.account === 'object' ? profile.account : {}
  const telemetry = profile.telemetry && typeof profile.telemetry === 'object' ? profile.telemetry : {}

  const sanitizedGeo = geo
    ? {
        country: cleanText(geo.country),
        iso3166: cleanText(geo.iso3166),
        region: cleanText(geo.region),
        region_code: cleanText(geo.region_code),
        city: cleanText(geo.city),
        timezone: cleanText(geo.timezone),
        locale: cleanText(geo.locale),
        source: cleanText(geo.source),
      }
    : null

  if (isCodex) {
    const codexOsRel =
      device.os_release && typeof device.os_release === 'object' && !Array.isArray(device.os_release)
        ? {
            id: cleanText(device.os_release.id),
            version_id: cleanText(device.os_release.version_id),
          }
        : null
    return {
      schema_version: Number(profile.schema_version) || UNIFIED_IDENTITY_SCHEMA_VERSION,
      provider: 'codex',
      platform: cleanText(profile.platform) || CODEX_DEFAULT_PLATFORM,
      fingerprint_rev: Number.isInteger(Number(profile.fingerprint_rev)) ? Number(profile.fingerprint_rev) : 1,
      created_at: cleanText(profile.created_at),
      updated_at: cleanText(profile.updated_at),
      egress: {
        bound_ip: cleanText(egress.bound_ip),
        request_ip_address: cleanText(egress.request_ip_address),
        geo: sanitizedGeo,
      },
      device: {
        hostname: cleanText(device.hostname),
        mac_address: cleanText(device.mac_address),
        machine_id: cleanText(device.machine_id),
        hardware_uuid: cleanText(device.hardware_uuid),
        hardware_identifier: cleanText(device.hardware_identifier),
        device_fingerprint: cleanText(device.device_fingerprint),
        installation_id: cleanText(device.installation_id),
        source_profile: cleanText(device.source_profile),
        os_id: cleanText(device.os_id),
        os_name: cleanText(device.os_name),
        os_version: cleanText(device.os_version),
        os_release: codexOsRel,
        machine: cleanText(device.machine) || CODEX_MACHINE_ARCH,
        term: cleanText(device.term),
        timezone: cleanText(device.timezone),
        locale: cleanText(device.locale),
      },
      account: {
        email: cleanText(account.email || account.principal_email),
        chatgpt_account_id: cleanText(account.chatgpt_account_id),
      },
      telemetry: {
        enabled: typeof telemetry.enabled === 'boolean' ? telemetry.enabled : false,
        mode: normalizeTelemetryMode(telemetry.mode),
      },
    }
  }

  return {
    schema_version: Number(profile.schema_version) || UNIFIED_IDENTITY_SCHEMA_VERSION,
    platform: cleanText(profile.platform) || DEFAULT_UNIFIED_PLATFORM,
    fingerprint_rev: Number.isInteger(Number(profile.fingerprint_rev)) ? Number(profile.fingerprint_rev) : 1,
    created_at: cleanText(profile.created_at),
    updated_at: cleanText(profile.updated_at),
    egress: {
      bound_ip: cleanText(egress.bound_ip),
      request_ip_address: cleanText(egress.request_ip_address),
      use_client_ip_as_quota_user:
        typeof egress.use_client_ip_as_quota_user === 'boolean' ? egress.use_client_ip_as_quota_user : true,
      block_in_embargoed_countries:
        typeof egress.block_in_embargoed_countries === 'boolean' ? egress.block_in_embargoed_countries : false,
      geo: sanitizedGeo,
    },
    device: {
      hostname: cleanText(device.hostname),
      mac_address: cleanText(device.mac_address),
      machine_id: cleanText(device.machine_id),
      hardware_uuid: cleanText(device.hardware_uuid),
      hardware_identifier: cleanText(device.hardware_identifier),
      device_fingerprint: cleanText(device.device_fingerprint),
      installation_id: cleanText(device.installation_id),
      clearcut_device_id: cleanText(device.clearcut_device_id),
      source_profile: cleanText(device.source_profile),
      os_name: cleanText(device.os_name),
      os_version: cleanText(device.os_version),
      timezone: cleanText(device.timezone),
      locale: cleanText(device.locale),
    },
    account: {
      principal_email: cleanText(account.principal_email),
      oauth_client_id: cleanText(account.oauth_client_id),
      tos_accepted: typeof account.tos_accepted === 'boolean' ? account.tos_accepted : null,
      is_gcp_tos: typeof account.is_gcp_tos === 'boolean' ? account.is_gcp_tos : null,
      has_firebase_id_token: Boolean(account.has_firebase_id_token),
    },
    telemetry: {
      enabled: typeof telemetry.enabled === 'boolean' ? telemetry.enabled : true,
      mode: normalizeTelemetryMode(telemetry.mode),
      clearcut_per_device_sampling:
        typeof telemetry.clearcut_per_device_sampling === 'boolean' ? telemetry.clearcut_per_device_sampling : true,
    },
  }
}

function writeFileAtomicMode600(destPath, content) {
  const dir = path.dirname(destPath)
  fs.mkdirSync(dir, { recursive: true, mode: 0o700 })
  const tmp = path.join(dir, `.${path.basename(destPath)}.${process.pid}.${crypto.randomBytes(4).toString('hex')}.tmp`)
  try {
    fs.writeFileSync(tmp, content, { encoding: 'utf8', mode: 0o600 })
    if (process.platform !== 'win32') fs.chmodSync(tmp, 0o600)
    fs.renameSync(tmp, destPath)
    if (process.platform !== 'win32') fs.chmodSync(destPath, 0o600)
  } catch (err) {
    try {
      fs.rmSync(tmp, { force: true })
    } catch {}
    throw err
  }
}

/**
 * Atomically write `installation_id` (mode 0600) into both AGY CLI and IDE
 * config directories under `agyHomeDir`.
 */
export function writeAgyInstallationIds(agyHomeDir, installationId) {
  const home = String(agyHomeDir ?? '').trim()
  if (!home) throw new Error('agyHomeDir required')
  const cleanId = String(installationId ?? '')
    .trim()
    .toLowerCase()
  if (!isRfc4122Uuid(cleanId)) {
    throw new Error(`invalid installationId: ${installationId}`)
  }
  const cliPath = path.join(home, '.gemini', 'antigravity-cli', 'installation_id')
  const idePath = path.join(home, '.gemini', 'antigravity-ide', 'installation_id')
  writeFileAtomicMode600(cliPath, cleanId)
  writeFileAtomicMode600(idePath, cleanId)
  return { cliPath, idePath, installationId: cleanId }
}

const MAX_RESTORE_SYSFILE_ENTRIES = 128

function cloneSafeIdentityValue(value, depth = 0) {
  if (depth > 8) return undefined
  if (value === null || typeof value === 'string' || typeof value === 'number' || typeof value === 'boolean') {
    return value
  }
  if (Array.isArray(value)) {
    return value.map((item) => cloneSafeIdentityValue(item, depth + 1)).filter((item) => item !== undefined)
  }
  if (typeof value === 'object') {
    const out = {}
    for (const [key, val] of Object.entries(value)) {
      if (key === '__proto__' || key === 'constructor' || key === 'prototype') continue
      const cloned = cloneSafeIdentityValue(val, depth + 1)
      if (cloned !== undefined) out[key] = cloned
    }
    return out
  }
  return undefined
}

function assertNotSymlinkPath(targetPath) {
  try {
    const st = fs.lstatSync(targetPath)
    if (st.isSymbolicLink()) {
      const err = new Error(`refusing to traverse symlink: ${path.basename(targetPath)}`)
      err.code = 'invalid_computer_file'
      throw err
    }
    return st
  } catch (err) {
    if (err?.code === 'ENOENT') return null
    throw err
  }
}

function ensureSafeSubdir(rootDir, segments = []) {
  const rootSt = assertNotSymlinkPath(rootDir)
  if (rootSt && !rootSt.isDirectory()) {
    const err = new Error('computer directory is not a directory')
    err.code = 'invalid_computer_file'
    throw err
  }
  if (!rootSt) fs.mkdirSync(rootDir, { recursive: true, mode: 0o755 })
  if (process.platform !== 'win32' && (!rootSt || (rootSt.mode & 0o777) !== 0o755)) {
    fs.chmodSync(rootDir, 0o755)
  }
  let current = rootDir
  for (const seg of segments) {
    if (!SAFE_BASENAME_RE.test(seg) || seg === '.' || seg === '..') {
      const err = new Error(`invalid computer directory segment: ${seg}`)
      err.code = 'invalid_computer_file'
      throw err
    }
    current = path.join(current, seg)
    const st = assertNotSymlinkPath(current)
    if (st && !st.isDirectory()) {
      const err = new Error(`expected directory: ${seg}`)
      err.code = 'invalid_computer_file'
      throw err
    }
    if (!st) fs.mkdirSync(current, { mode: 0o755 })
    if (process.platform !== 'win32' && (!st || (st.mode & 0o777) !== 0o755)) {
      fs.chmodSync(current, 0o755)
    }
  }
  return current
}

function writeSafeSystemTextFile(dirPath, fileName, text, { mode = 0o644 } = {}) {
  if (!SAFE_BASENAME_RE.test(fileName) || fileName === '.' || fileName === '..') {
    const err = new Error(`invalid system file name: ${fileName}`)
    err.code = 'invalid_computer_file'
    throw err
  }
  const buf = Buffer.from(String(text), 'utf8')
  if (buf.length > MAX_SYSTEM_FILE_BYTES) {
    const err = new Error(`system file exceeds 64 KiB: ${fileName}`)
    err.code = 'invalid_computer_file'
    throw err
  }
  const dest = path.join(dirPath, fileName)
  const st = assertNotSymlinkPath(dest)
  if (st && !st.isFile()) {
    const err = new Error(`system file target is not a regular file: ${fileName}`)
    err.code = 'invalid_computer_file'
    throw err
  }
  const tmp = path.join(dirPath, `.${fileName}.${process.pid}.${crypto.randomBytes(4).toString('hex')}.tmp`)
  try {
    fs.writeFileSync(tmp, buf, { mode })
    if (process.platform !== 'win32') fs.chmodSync(tmp, mode)
    fs.renameSync(tmp, dest)
  } catch (err) {
    try {
      fs.rmSync(tmp, { force: true })
    } catch {}
    throw err
  }
}

/**
 * Clone `computer-profile.json` for stateless portable export, stripping
 * slot-bound `env_id` and `seed_id`.
 */
export function exportPortableComputerProfile(profile) {
  if (!profile || typeof profile !== 'object' || Array.isArray(profile)) return null
  const cloned = cloneSafeIdentityValue(profile)
  if (!cloned || typeof cloned !== 'object') return null
  delete cloned.env_id
  delete cloned.seed_id
  return cloned
}

/**
 * Materialize an imported portable unified computer identity (`computer-profile.json`,
 * `system/{etc,dmi/id,hardware}/*`, optional `identity.json`, and `localtime`) into
 * `outDir` without regenerating hardware fingerprints or `installation_id`.
 */
export function materializeUnifiedComputerIdentity({
  outDir,
  envId,
  provider,
  computerProfile,
  systemFiles = null,
  identityJson = null,
  requestIp = null,
  proxyGeo = null,
  telemetryEnabled,
  telemetryMode,
  account = null,
  fallbackSeed,
  randomFn,
  zoneinfoRoot,
} = {}) {
  const cleanEnvId = String(envId ?? '').trim()
  if (!cleanEnvId) throw new Error('envId required')
  const resolvedOutDir = String(outDir ?? '').trim()
  if (!resolvedOutDir) throw new Error('outDir required')
  if (!computerProfile || typeof computerProfile !== 'object' || Array.isArray(computerProfile)) {
    const err = new Error('computerProfile must be an object')
    err.code = 'invalid_computer_profile'
    throw err
  }
  const baseProfile = cloneSafeIdentityValue(computerProfile)
  if (!baseProfile?.device || typeof baseProfile.device !== 'object' || Array.isArray(baseProfile.device)) {
    const err = new Error('computerProfile.device must be an object')
    err.code = 'invalid_computer_profile'
    throw err
  }

  const normalizedProvider = normalizeProvider(provider || baseProfile.provider || 'gemini')
  const isCodex = normalizedProvider === 'codex'
  const prevEgress =
    baseProfile.egress && typeof baseProfile.egress === 'object' && !Array.isArray(baseProfile.egress)
      ? baseProfile.egress
      : {}
  const prevGeo =
    prevEgress.geo && typeof prevEgress.geo === 'object' && !Array.isArray(prevEgress.geo) ? prevEgress.geo : null
  const prevTz = validTimezone(prevGeo?.timezone) || validTimezone(baseProfile.device?.timezone)
  let resolvedGeo
  if (prevGeo && prevTz) {
    resolvedGeo = {
      country: cleanText(prevGeo.country),
      iso3166: normalizeIso3166(prevGeo.iso3166, prevGeo.country),
      region: cleanText(prevGeo.region),
      region_code: cleanText(prevGeo.region_code),
      city: cleanText(prevGeo.city),
      timezone: prevTz,
      locale: normalizeBcp47Locale(prevGeo.locale || baseProfile.device?.locale, prevGeo.iso3166),
      source: cleanText(prevGeo.source) || 'imported',
    }
  } else {
    resolvedGeo =
      normalizeGeoCandidate(proxyGeo, 'proxy_geo') ||
      (prevTz
        ? {
            country: '',
            iso3166: 'US',
            region: '',
            region_code: '',
            city: '',
            timezone: prevTz,
            locale: normalizeBcp47Locale(baseProfile.device?.locale, 'US'),
            source: 'imported',
          }
        : pickFallbackGeo({ fallbackSeed: fallbackSeed || cleanEnvId, randomFn }))
  }

  const resolvedTz = resolvedGeo.timezone || DEFAULT_TIMEZONE
  const resolvedPosixLocale = toPosixLocale(resolvedGeo.locale || baseProfile.device?.posix_locale)
  const boundIp = normalizeIp(prevEgress.bound_ip) || null
  const effectiveRequestIp =
    normalizeIp(requestIp) || normalizeIp(proxyGeo?.ip) || normalizeIp(prevEgress.request_ip_address) || boundIp || null

  const prevTelemetry =
    baseProfile.telemetry && typeof baseProfile.telemetry === 'object' && !Array.isArray(baseProfile.telemetry)
      ? baseProfile.telemetry
      : {}
  const effectiveTelemetryEnabled =
    typeof telemetryEnabled === 'boolean'
      ? telemetryEnabled
      : typeof prevTelemetry.enabled === 'boolean'
        ? prevTelemetry.enabled
        : !isCodex
  const effectiveTelemetryMode =
    telemetryMode !== undefined ? normalizeTelemetryMode(telemetryMode) : normalizeTelemetryMode(prevTelemetry.mode)

  const prevAccount =
    baseProfile.account && typeof baseProfile.account === 'object' && !Array.isArray(baseProfile.account)
      ? baseProfile.account
      : {}
  const mergedAccount = account
    ? normalizeAccountMeta({ ...prevAccount, ...account }, normalizedProvider)
    : normalizeAccountMeta(prevAccount, normalizedProvider)

  const nowIso = new Date().toISOString()
  delete baseProfile.seed_id
  const nextProfile = {
    ...baseProfile,
    schema_version: Number(baseProfile.schema_version) || UNIFIED_IDENTITY_SCHEMA_VERSION,
    provider: normalizedProvider,
    platform: cleanText(baseProfile.platform) || (isCodex ? CODEX_DEFAULT_PLATFORM : DEFAULT_UNIFIED_PLATFORM),
    env_id: cleanEnvId,
    fingerprint_rev:
      Number.isInteger(Number(baseProfile.fingerprint_rev)) && Number(baseProfile.fingerprint_rev) >= 1
        ? Number(baseProfile.fingerprint_rev)
        : 1,
    created_at: cleanText(baseProfile.created_at) || nowIso,
    updated_at: nowIso,
    egress: {
      ...prevEgress,
      bound_ip: boundIp,
      request_ip_address: effectiveRequestIp,
      ...(isCodex
        ? {}
        : {
            use_client_ip_as_quota_user:
              typeof prevEgress.use_client_ip_as_quota_user === 'boolean'
                ? prevEgress.use_client_ip_as_quota_user
                : true,
            block_in_embargoed_countries:
              typeof prevEgress.block_in_embargoed_countries === 'boolean'
                ? prevEgress.block_in_embargoed_countries
                : false,
          }),
      geo: resolvedGeo,
    },
    device: {
      ...baseProfile.device,
      timezone: cleanText(baseProfile.device.timezone) || resolvedTz,
      locale: cleanText(baseProfile.device.locale) || resolvedGeo.locale,
      posix_locale: cleanText(baseProfile.device.posix_locale) || resolvedPosixLocale,
    },
    account: mergedAccount,
    telemetry: {
      ...prevTelemetry,
      enabled: effectiveTelemetryEnabled,
      mode: effectiveTelemetryMode,
      ...(isCodex
        ? {}
        : {
            clearcut_per_device_sampling:
              typeof prevTelemetry.clearcut_per_device_sampling === 'boolean'
                ? prevTelemetry.clearcut_per_device_sampling
                : true,
          }),
    },
  }

  // Pre-validate systemFiles before mutating disk.
  const sf = systemFiles && typeof systemFiles === 'object' && !Array.isArray(systemFiles) ? systemFiles : {}
  for (const scalarKey of ['hostname', 'machine_id', 'timezone', 'locale', 'os_release', 'kin_computer']) {
    if (sf[scalarKey] == null) continue
    if (typeof sf[scalarKey] !== 'string') {
      const err = new Error(`system_files.${scalarKey} must be a string`)
      err.code = 'invalid_computer_file'
      throw err
    }
    if (Buffer.byteLength(sf[scalarKey], 'utf8') > MAX_SYSTEM_FILE_BYTES) {
      const err = new Error(`system_files.${scalarKey} exceeds 64 KiB`)
      err.code = 'invalid_computer_file'
      throw err
    }
  }
  for (const mapKey of ['dmi', 'hardware']) {
    if (sf[mapKey] == null) continue
    if (typeof sf[mapKey] !== 'object' || Array.isArray(sf[mapKey])) {
      const err = new Error(`system_files.${mapKey} must be an object`)
      err.code = 'invalid_computer_file'
      throw err
    }
    const entries = Object.entries(sf[mapKey])
    if (entries.length > MAX_RESTORE_SYSFILE_ENTRIES) {
      const err = new Error(`system_files.${mapKey} exceeds ${MAX_RESTORE_SYSFILE_ENTRIES} entries`)
      err.code = 'invalid_computer_file'
      throw err
    }
    for (const [k, v] of entries) {
      if (!SAFE_BASENAME_RE.test(k) || k === '.' || k === '..') {
        const err = new Error(`invalid system_files.${mapKey} key: ${k}`)
        err.code = 'invalid_computer_file'
        throw err
      }
      if (typeof v !== 'string' && typeof v !== 'number' && typeof v !== 'boolean') {
        const err = new Error(`invalid system_files.${mapKey}.${k} value`)
        err.code = 'invalid_computer_file'
        throw err
      }
      if (Buffer.byteLength(String(v), 'utf8') > MAX_SYSTEM_FILE_BYTES) {
        const err = new Error(`system_files.${mapKey}.${k} exceeds 64 KiB`)
        err.code = 'invalid_computer_file'
        throw err
      }
    }
  }

  ensureSafeSubdir(resolvedOutDir)
  const etcDir = ensureSafeSubdir(resolvedOutDir, ['system', 'etc'])

  const hostname = String(sf.hostname ?? nextProfile.device.hostname ?? '').trim()
  if (hostname) writeSafeSystemTextFile(etcDir, 'hostname', `${hostname}\n`)
  const machineId = String(sf.machine_id ?? nextProfile.device.machine_id ?? '')
    .trim()
    .toLowerCase()
  if (machineId) writeSafeSystemTextFile(etcDir, 'machine-id', `${machineId}\n`)
  const fileTz = validTimezone(sf.timezone) || resolvedTz
  writeSafeSystemTextFile(etcDir, 'timezone', `${fileTz}\n`)
  const fileLocale = toPosixLocale(sf.locale || nextProfile.device.posix_locale || resolvedPosixLocale)
  if (fileLocale) writeSafeSystemTextFile(etcDir, 'locale.conf', `LANG=${fileLocale}\n`)
  if (typeof sf.os_release === 'string' && sf.os_release.length > 0) {
    writeSafeSystemTextFile(etcDir, 'os-release', sf.os_release)
  }
  if (typeof sf.kin_computer === 'string' && sf.kin_computer.length > 0) {
    writeSafeSystemTextFile(etcDir, 'kin-computer', sf.kin_computer)
  }

  for (const [mapKey, relParts] of [
    ['dmi', ['system', 'dmi', 'id']],
    ['hardware', ['system', 'hardware']],
  ]) {
    const entries = sf[mapKey]
    if (!entries || typeof entries !== 'object') continue
    const targetDir = ensureSafeSubdir(resolvedOutDir, relParts)
    for (const [k, v] of Object.entries(entries)) {
      const str = String(v)
      writeSafeSystemTextFile(targetDir, k, str.endsWith('\n') ? str : `${str}\n`)
    }
  }

  const timezoneSync = syncComputerSystemTimezone(resolvedOutDir, fileTz, { zoneinfoRoot })

  if (identityJson && typeof identityJson === 'object' && !Array.isArray(identityJson)) {
    const cleanIdentity = cloneSafeIdentityValue(identityJson)
    if (cleanIdentity && typeof cleanIdentity === 'object') {
      delete cleanIdentity.vm_id
      const idPath = path.join(resolvedOutDir, 'identity.json')
      const idSt = assertNotSymlinkPath(idPath)
      if (idSt && !idSt.isFile()) {
        const err = new Error('identity.json target is not a regular file')
        err.code = 'invalid_computer_file'
        throw err
      }
      atomicWriteJson(idPath, `${JSON.stringify(cleanIdentity, null, 2)}\n`, { mode: 0o644 })
      if (process.platform !== 'win32') fs.chmodSync(idPath, 0o644)
    }
  }

  const profilePath = path.join(resolvedOutDir, COMPUTER_PROFILE_FILENAME)
  const profileSt = assertNotSymlinkPath(profilePath)
  if (profileSt && !profileSt.isFile()) {
    const err = new Error(`${COMPUTER_PROFILE_FILENAME} target is not a regular file`)
    err.code = 'invalid_computer_file'
    throw err
  }
  atomicWriteJson(profilePath, `${JSON.stringify(nextProfile, null, 2)}\n`, { mode: 0o644 })
  if (process.platform !== 'win32') fs.chmodSync(profilePath, 0o644)

  const collected = collectComputerSystemFiles(resolvedOutDir, {
    timezone: fileTz,
    locale: fileLocale,
  })
  return {
    profile: nextProfile,
    computerDir: resolvedOutDir,
    profilePath,
    systemFiles: collected,
    timezoneSync,
  }
}
