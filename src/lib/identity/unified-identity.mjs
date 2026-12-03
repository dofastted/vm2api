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
export const COMPUTER_PROFILE_FILENAME = 'computer-profile.json'

const MAC_RE = /^([0-9a-f]{2}:){5}[0-9a-f]{2}$/
const ISO3166_RE = /^[A-Z]{2}$/
const SAFE_BASENAME_RE = /^[A-Za-z0-9._-]+$/
const MAX_SYSTEM_FILE_BYTES = 64 * 1024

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
export function deriveDeviceIdentifiers({ seedId, identityJson, fallbackMac = '' } = {}) {
  const cleanSeedId = String(seedId ?? '').trim()
  if (!cleanSeedId) throw new Error('seedId required for device identifier derivation')
  if (!identityJson || typeof identityJson !== 'object' || Array.isArray(identityJson)) {
    throw new Error('identityJson object required')
  }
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
  const installation_id = formatDeterministicUuidV4(installHmac)

  const osRelease =
    identityJson.os_release && typeof identityJson.os_release === 'object' ? identityJson.os_release : {}

  return {
    hardware_uuid,
    mac_address,
    machine_id,
    hostname,
    hardware_identifier,
    device_fingerprint,
    installation_id,
    clearcut_device_id: installation_id,
    source_profile,
    sys_vendor: String(hw.sys_vendor || '').trim(),
    product_name: String(hw.model_identifier || hw.marketing_name || '').trim(),
    cpu_brand: String(hw.cpu_brand || identityJson.cpu_model_id || '').trim(),
    os_name: String(osRelease.name || 'Microsoft Windows 11 Pro').trim(),
    os_version: String(osRelease.version_id || '23H2').trim(),
    os_build: String(osRelease.version_codename || '22631').trim(),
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

function normalizeAccountMeta(account = {}) {
  const src = account && typeof account === 'object' && !Array.isArray(account) ? account : {}
  return {
    principal_email: cleanText(src.principal_email),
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
 * Create (or reuse for the exact same `seedId`) a unified native Windows
 * computer identity profile and persist `<outDir>/computer-profile.json`.
 */
export function createUnifiedComputerIdentity({
  projectRoot,
  envId,
  outDir,
  boundIp = null,
  requestIp = null,
  proxyGeo = null,
  explicitGeo = null,
  fingerprintRev = 1,
  telemetryEnabled = true,
  telemetryMode = 'inherit',
  account = {},
  platform = DEFAULT_UNIFIED_PLATFORM,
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

  const normalizedPlatform = String(platform || DEFAULT_UNIFIED_PLATFORM)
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
  const seedChanged = Boolean(
    (prevProfile && prevProfile.seed_id && prevProfile.seed_id !== seedId) ||
      (prevIdentity && prevIdentity.vm_id && prevIdentity.vm_id !== seedId) ||
      (prevProfile && prevProfile.platform && prevProfile.platform !== normalizedPlatform),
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
    telemetry: telemetryEnabled ? 'on' : 'off',
    force: shouldForce,
  })

  syncComputerSystemTimezone(resolvedOutDir, geo.timezone, { zoneinfoRoot })

  const identityJson = readComputerIdentityJson(resolvedOutDir)
  if (!identityJson) {
    throw new Error(`missing identity.json in computer directory: ${resolvedOutDir}`)
  }
  const deviceIds = deriveDeviceIdentifiers({
    seedId,
    identityJson,
    fallbackMac: computer.mac,
  })

  const now = new Date().toISOString()
  const profile = {
    schema_version: UNIFIED_IDENTITY_SCHEMA_VERSION,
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
      use_client_ip_as_quota_user: true,
      block_in_embargoed_countries: false,
      geo,
    },
    device: {
      ...deviceIds,
      platform: normalizedPlatform,
      locale: geo.locale,
      posix_locale: posixLocale,
      timezone: geo.timezone,
    },
    account: normalizeAccountMeta(account),
    telemetry: {
      enabled: Boolean(telemetryEnabled),
      mode: normalizeTelemetryMode(telemetryMode),
      clearcut_per_device_sampling: true,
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

  const nextProfile = {
    ...baseProfile,
    updated_at: new Date().toISOString(),
    egress: {
      ...(baseProfile.egress && typeof baseProfile.egress === 'object' ? baseProfile.egress : {}),
      bound_ip: baseProfile.egress?.bound_ip ?? null,
      request_ip_address: nextRequestIp,
      use_client_ip_as_quota_user:
        typeof baseProfile.egress?.use_client_ip_as_quota_user === 'boolean'
          ? baseProfile.egress.use_client_ip_as_quota_user
          : true,
      block_in_embargoed_countries:
        typeof baseProfile.egress?.block_in_embargoed_countries === 'boolean'
          ? baseProfile.egress.block_in_embargoed_countries
          : false,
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
  if (computerDir) {
    timezoneSync = syncComputerSystemTimezone(computerDir, nextGeo.timezone, { zoneinfoRoot })
    profilePath = path.join(computerDir, COMPUTER_PROFILE_FILENAME)
    fs.mkdirSync(computerDir, { recursive: true, mode: 0o755 })
    atomicWriteJson(profilePath, `${JSON.stringify(nextProfile, null, 2)}\n`, { mode: 0o644 })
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
 * Strict allowlist view of a computer profile for panel/API responses.
 * Guaranteed never to include any raw token or secret material.
 */
export function sanitizeComputerProfileForApi(profile) {
  if (!profile || typeof profile !== 'object' || Array.isArray(profile)) return null
  const egress = profile.egress && typeof profile.egress === 'object' ? profile.egress : {}
  const geo = egress.geo && typeof egress.geo === 'object' ? egress.geo : null
  const device = profile.device && typeof profile.device === 'object' ? profile.device : {}
  const account = profile.account && typeof profile.account === 'object' ? profile.account : {}
  const telemetry = profile.telemetry && typeof profile.telemetry === 'object' ? profile.telemetry : {}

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
      geo: geo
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
        : null,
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
