import { execFile } from 'node:child_process'
import { createHash, createPublicKey, randomBytes, randomUUID, verify } from 'node:crypto'
import fs from 'node:fs'
import path from 'node:path'
import { promisify } from 'node:util'
import {
  CRAG_GEMINI_PRODUCT,
  readCragGeminiPackageAuthority,
  readPinnedCragGeminiAuthority,
  readPinnedCragGeminiPublicKeySha256,
} from './payload.mjs'
import { validateArtifactGrantResponse } from '../admin/artifact-grant.mjs'
import { payloadContainsMachineCode as payloadContainsMachineCodeGemini } from '../vm/crag-license.mjs'

const execFileAsync = promisify(execFile)

const DEFAULT_AUTHORITY = 'https://www.vm2api.org/gemini'
const HOST_DOMAIN = 'crag-gemini-host-v1:'
const HOST_ID_MOUNT = '/run/crag-host-machine-id'
const MAX_HOST_ENTITLEMENT_BYTES = 1536 * 1024
const MAX_SUBSCRIPTION_TOKEN_BYTES = 8192
const MAX_HOST_ROSTER_ENTRIES = 10_000
const MAX_HOST_GRANTS = 10_000
const MAX_DEFERRED_RELEASES = 10_000
const MAX_DEFERRED_RELEASE_BYTES = 4 * 1024 * 1024
const HEX64 = /^[a-f0-9]{64}$/
const ORDER_ID_RE = /^[0-9a-zA-Z_-]{1,64}$/
const VOUCHER_RE = /^CRAGR1\.[A-Za-z0-9_-]{43}$/
const RENEWAL_PROOF_RE = /^CRAGRP1\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+$/
const EXPIRY_PROBE_BACKOFF_MS = [60_000, 300_000, 900_000, 1_800_000, 3_600_000]
const RETRYABLE_READ_ACTIONS = new Set(['status', 'orders'])
const RETRYABLE_HTTP_STATUSES = new Set([429, 502, 503, 504])
const DEFAULT_TRANSIENT_RETRY_DELAY_MS = 1_500
const MAX_TRANSIENT_RETRY_DELAY_MS = 5_000

function parseRetryAfterSec(value) {
  if (typeof value !== 'string') return 0
  const trimmed = value.trim()
  if (!trimmed) return 0
  if (/^\d+$/.test(trimmed)) return Math.min(3600, Number(trimmed))
  const parsedMs = Date.parse(trimmed)
  if (!Number.isFinite(parsedMs)) return 0
  return Math.max(0, Math.min(3600, Math.ceil((parsedMs - Date.now()) / 1000)))
}

function applyJitter(baseMs, ratio = 0.15) {
  if (!Number.isFinite(baseMs) || baseMs <= 0 || !ratio) return Math.max(0, Math.round(baseMs || 0))
  const factor = 1 + (Math.random() * 2 - 1) * ratio
  return Math.max(0, Math.round(baseMs * factor))
}

function sleepMs(ms) {
  if (!Number.isFinite(ms) || ms <= 0) return Promise.resolve()
  return new Promise((resolve) => {
    const timer = setTimeout(resolve, ms)
    timer.unref?.()
  })
}

const AUTHORITY_ERRORS = new Map([
  ['redeem_unavailable', 404],
  ['host_redeem_conflict', 409],
  ['issuer_mismatch', 409],
  ['payload_key_unknown', 400],
  ['payload_key_conflict', 409],
  ['host_binding_conflict', 409],
  ['host_subscription_inactive', 403],
  ['auth_forbidden', 403],
  ['not_found', 404],
  ['slot_limit_reached', 409],
  ['renewal_unavailable', 409],
  ['host_transfer_cooldown', 409],
  ['request_conflict', 409],
  ['invalid_request', 400],
  ['license_invalid', 400],
  ['license_binding_mismatch', 400],
])

export const RECOVERABLE_GEMINI_SEAT_CODES = new Set([
  'license_required',
  'license_binding_mismatch',
  'license_expired',
  'license_payload_key_mismatch',
  'license_format_superseded',
])

export const GEMINI_SANDBOX_ERROR_CODES = new Set(['gemini_sandbox_apparmor_restricted', 'gemini_sandbox_unavailable'])

export const GEMINI_HOST_RESOURCE_ERROR_CODES = new Set(['gemini_host_resource_exhausted'])

export const GEMINI_HOST_RESOURCE_MESSAGES = {
  gemini_host_resource_exhausted:
    '宿主机文件描述符耗尽（EMFILE/ENFILE），Gemini 许可进程无法启动；请重启 vm2api-gemini 服务并检查 Unix 控制连接池是否泄漏。',
}

export const GEMINI_SANDBOX_MESSAGES = {
  gemini_sandbox_apparmor_restricted:
    '宿主机 AppArmor 限制了非特权 user namespace，导致 Gemini 沙箱无法启动；请在宿主机执行 prepare-gemini 或前往「设置 → Gemini 维护」执行修复安装',
  gemini_sandbox_unavailable:
    '宿主机非特权沙箱（bwrap）不可用，无法启动 Gemini 隔离进程；请前往「设置 → Gemini 维护」诊断宿主并检查宿主服务日志',
}

export const GEMINI_LICENSE_MESSAGES = {
  license_required: '当前 Gemini OAuth 环境尚未绑定 CRAGGemini 订阅授权名额，请先绑定授权名额或激活许可。',
  license_expired: 'CRAGGemini 宿主机订阅或实例许可已过期，请续费或重新激活。',
  license_not_yet_valid: 'CRAGGemini 许可尚未生效，请检查系统 UTC 时间。',
  license_invalid: 'CRAGGemini 订阅许可或签名载荷无效。',
  license_binding_mismatch: 'CRAGGemini 许可与当前环境、设备或宿主机订阅名单不匹配。',
  license_payload_key_mismatch: 'CRAGGemini 授权名额许可与当前已安装加密载荷密钥不匹配，请重新绑定授权名额以换签。',
  license_unconfigured: 'CRAGGemini 尚未配置加密载荷或订阅信任根。',
  license_format_superseded: '当前 CRAGGemini 许可格式已过期，请重新绑定授权名额以换签新版许可。',
  gemini_subscription_sync_pending: 'CRAGGemini 宿主订阅正在同步上次变更，请稍候自动恢复或点击「继续同步订阅」。',
  gemini_subscription_oauth_only: '纯 API Key 模式不运行 CRAGGemini，无需绑定 CRAG 订阅授权名额。',
  gemini_subscription_not_active: '请先为宿主机兑换 CRAGGemini 订阅凭证。',
  gemini_subscription_reclaim_unsupported: '当前宿主机订阅版本不支持 CRAGH2 授权名额回收，请先升级订阅格式。',
  gemini_subscription_authority_unavailable: '无法连接 CRAGGemini 授权中心，请稍后重试。',
  gemini_subscription_invalid_entitlement: 'CRAGGemini 授权中心返回的宿主权益签名无效。',
  gemini_subscription_invalid_voucher: '请输入有效的 CRAGR1 兑换码。',
  gemini_subscription_package_unready:
    '宿主机尚未安装可信的 CRAGGemini 加密载荷，请前往「设置 → Gemini 维护」安装或修复后再试。',
  gemini_subscription_busy: 'CRAGGemini 订阅操作正在进行中，请稍后重试。',
  gemini_subscription_invalid_reclaim: 'CRAGGemini 待回收授权名额队列损坏或宿主机标识不匹配，已中止删除以防授权名额泄露。',
  gemini_subscription_reclaim_limit: 'CRAGGemini 待回收授权名额队列已达上限，请先同步订阅清理后再删除。',
  gemini_subscription_invalid_code: '请输入有效的 CRAGS1 / CRAGL1 / CRAGK1 许可码。',
  slot_limit_reached: 'CRAGGemini 宿主机订阅授权名额已满，请先删除/释放旧环境或扩容订阅。',
  host_subscription_inactive: 'CRAGGemini 宿主机订阅未激活或已过期。',
  host_binding_conflict: '该 Gemini 环境已绑定到其他设备密钥，无法覆盖。',
  redeem_unavailable: '该 CRAGR1 兑换码不可用或已被兑换。',
  host_redeem_conflict: '该 CRAGR1 兑换码已绑定到其他宿主机。',
  issuer_mismatch: 'CRAGGemini 授权中心不认可当前宿主载荷的签发公钥，请核对授权地址与 CRAGGemini 载荷版本。',
  payload_key_unknown: 'CRAGGemini 授权中心未登记当前宿主载荷密钥，请更新 CRAGGemini 载荷后重试。',
  payload_key_conflict: 'CRAGGemini 载荷密钥与当前订阅状态冲突，请检查载荷版本后重试。',
  renewal_unavailable: '当前 CRAGGemini 订阅暂不可续期。',
  host_transfer_cooldown: '宿主机迁移尚在冷却期内，请稍后重试。',
  request_conflict: 'CRAGGemini 授权请求存在冲突，请稍后重试。',
  invalid_request: 'CRAGGemini 授权请求参数无效，请核对版本后重试。',
  auth_forbidden: 'CRAGGemini 授权中心拒绝了宿主机凭据。',
  not_found: '授权中心未找到对应的宿主机订阅或载荷密钥。',
  gemini_purchase_required: '请先购买或兑换有效的 CRAGGemini 宿主机订阅后再下载或更新。',
}

function fail(code, status = 500, extra = {}) {
  const message = GEMINI_LICENSE_MESSAGES[code] || code
  return Object.assign(new Error(message), { code, status, ...extra })
}

const sha256Hex = (data) => createHash('sha256').update(data).digest('hex')

function normalizeDeviceUuid(value) {
  if (typeof value !== 'string') return null
  const clean = value.trim().toLowerCase().replaceAll('-', '')
  if (!/^[a-f0-9]{32}$/.test(clean) || /^(0{32}|f{32})$/.test(clean)) return null
  return clean
}

function uuidToHostId(value) {
  const clean = normalizeDeviceUuid(value)
  return clean ? sha256Hex(`${HOST_DOMAIN}${clean}`) : null
}

function decodeBase64Url(value, expectedLength = null) {
  if (typeof value !== 'string' || !/^[A-Za-z0-9_-]+$/.test(value)) throw fail('license_invalid', 403)
  const bytes = Buffer.from(value, 'base64url')
  if ((expectedLength != null && bytes.length !== expectedLength) || bytes.toString('base64url') !== value) {
    throw fail('license_invalid', 403)
  }
  return bytes
}

function validVoucher(code) {
  if (typeof code !== 'string' || !VOUCHER_RE.test(code)) return false
  const body = code.slice(7)
  return Buffer.from(body, 'base64url').toString('base64url') === body
}

function validVmId(value) {
  return (
    typeof value === 'string' &&
    value.length > 0 &&
    value.length <= 256 &&
    !value.includes('\0') &&
    value.trim() === value
  )
}

function exactKeys(obj, keys) {
  if (!obj || typeof obj !== 'object' || Array.isArray(obj)) throw fail('license_invalid', 403)
  const actual = Object.keys(obj)
  if (actual.length !== keys.length || keys.some((k) => !Object.hasOwn(obj, k))) {
    throw fail('license_invalid', 403)
  }
}

function verifyTokenEnvelope(code, prefix, domain, publicKey, maxBytes = MAX_SUBSCRIPTION_TOKEN_BYTES) {
  if (typeof code !== 'string' || code.length > maxBytes || Buffer.byteLength(code) > maxBytes) {
    throw fail('license_invalid', 403)
  }
  const parts = code.trim().split('.')
  if (parts.length !== 3 || parts[0] !== prefix) throw fail('license_invalid', 403)
  const raw = decodeBase64Url(parts[1])
  const sig = decodeBase64Url(parts[2], 64)
  const key = typeof publicKey === 'string' || Buffer.isBuffer(publicKey) ? createPublicKey(publicKey) : publicKey
  if (!verify(null, Buffer.concat([Buffer.from(domain), raw]), key, sig)) {
    throw fail('license_invalid', 403)
  }
  try {
    return JSON.parse(new TextDecoder('utf-8', { fatal: true }).decode(raw))
  } catch {
    throw fail('license_invalid', 403)
  }
}

function checkSlotLimitValue(limit) {
  if (limit === 'unlimited') return
  if (!Number.isSafeInteger(limit) || limit < 1 || limit > 2_147_483_647) {
    throw fail('license_invalid', 403)
  }
}

function slotLimitAllows(limit, seat) {
  if (!Number.isSafeInteger(seat) || seat < 1) return false
  if (limit === 'unlimited') return true
  return seat <= limit
}

function unionSlotLimit(a, b) {
  if (a === 'unlimited' || b === 'unlimited') return 'unlimited'
  return Math.min(2_147_483_647, a + b)
}

export function parseCragGeminiMachineCode(code) {
  if (typeof code !== 'string' || code.length > MAX_SUBSCRIPTION_TOKEN_BYTES || !code.startsWith('CRAGM1.')) {
    throw fail('license_invalid', 400)
  }
  const raw = decodeBase64Url(code.slice('CRAGM1.'.length))
  let parsed
  try {
    parsed = JSON.parse(new TextDecoder('utf-8', { fatal: true }).decode(raw))
  } catch {
    throw fail('license_invalid', 400)
  }
  exactKeys(parsed, ['version', 'product', 'vm_id', 'machine_id_hash', 'device_public_key'])
  if (
    parsed.version !== 1 ||
    parsed.product !== CRAG_GEMINI_PRODUCT ||
    !validVmId(parsed.vm_id) ||
    !HEX64.test(parsed.machine_id_hash)
  ) {
    throw fail('license_invalid', 400)
  }
  decodeBase64Url(parsed.device_public_key, 32)
  return parsed
}

export function effectiveGrantedSlots(grants, now = Math.floor(Date.now() / 1000)) {
  let limit = null
  for (const grant of grants) {
    if (grant.expires_at > now) {
      limit = limit === null ? grant.slots : unionSlotLimit(limit, grant.slots)
    }
  }
  return limit
}

export function verifyCragGeminiHostEntitlement(
  code,
  hostId,
  publicKey,
  { allowExpired = false, now = Math.floor(Date.now() / 1000) } = {},
) {
  if (typeof code !== 'string') throw fail('license_invalid', 403)
  const trimmed = code.trim()
  let claims
  if (trimmed.startsWith('CRAGH2.')) {
    claims = verifyTokenEnvelope(trimmed, 'CRAGH2', 'CRAGH2\0', publicKey, MAX_HOST_ENTITLEMENT_BYTES)
    exactKeys(claims, ['version', 'product', 'host_id', 'revision', 'issued_at', 'expires_at', 'slot_limit', 'roster'])
    if (
      claims.version !== 2 ||
      claims.product !== CRAG_GEMINI_PRODUCT ||
      !HEX64.test(claims.host_id) ||
      !Number.isSafeInteger(claims.revision) ||
      claims.revision < 1 ||
      !Number.isSafeInteger(claims.issued_at) ||
      claims.issued_at < 0 ||
      !Number.isSafeInteger(claims.expires_at) ||
      claims.expires_at <= claims.issued_at
    ) {
      throw fail('license_invalid', 403)
    }
    checkSlotLimitValue(claims.slot_limit)
    if (!Array.isArray(claims.roster) || claims.roster.length > MAX_HOST_ROSTER_ENTRIES) {
      throw fail('license_invalid', 403)
    }
    let prevSeat = 0
    const seen = new Set()
    for (const entry of claims.roster) {
      exactKeys(entry, ['seat', 'permit_sha256'])
      if (
        !Number.isSafeInteger(entry.seat) ||
        entry.seat <= prevSeat ||
        !slotLimitAllows(claims.slot_limit, entry.seat) ||
        !HEX64.test(entry.permit_sha256) ||
        seen.has(entry.permit_sha256)
      ) {
        throw fail('license_invalid', 403)
      }
      seen.add(entry.permit_sha256)
      prevSeat = entry.seat
    }
  } else if (trimmed.startsWith('CRAGH3.')) {
    claims = verifyTokenEnvelope(trimmed, 'CRAGH3', 'CRAGH3\0', publicKey, MAX_HOST_ENTITLEMENT_BYTES)
    exactKeys(claims, ['version', 'product', 'host_id', 'revision', 'issued_at', 'expires_at', 'grants'])
    if (
      claims.version !== 3 ||
      claims.product !== CRAG_GEMINI_PRODUCT ||
      !HEX64.test(claims.host_id) ||
      !Number.isSafeInteger(claims.revision) ||
      claims.revision < 1 ||
      !Number.isSafeInteger(claims.issued_at) ||
      claims.issued_at < 0 ||
      !Number.isSafeInteger(claims.expires_at) ||
      claims.expires_at <= claims.issued_at ||
      !Array.isArray(claims.grants) ||
      claims.grants.length < 1 ||
      claims.grants.length > MAX_HOST_GRANTS
    ) {
      throw fail('license_invalid', 403)
    }
    let prevExpiry = 0
    for (const grant of claims.grants) {
      exactKeys(grant, ['slots', 'expires_at'])
      checkSlotLimitValue(grant.slots)
      if (!Number.isSafeInteger(grant.expires_at) || grant.expires_at <= prevExpiry) {
        throw fail('license_invalid', 403)
      }
      prevExpiry = grant.expires_at
    }
    if (claims.expires_at !== prevExpiry) throw fail('license_invalid', 403)
  } else if (trimmed.startsWith('CRAGH1.')) {
    claims = verifyTokenEnvelope(trimmed, 'CRAGH1', 'CRAGH1\0', publicKey, MAX_SUBSCRIPTION_TOKEN_BYTES)
    exactKeys(claims, ['version', 'product', 'host_id', 'revision', 'issued_at', 'expires_at', 'slot_limit'])
    if (
      claims.version !== 1 ||
      claims.product !== CRAG_GEMINI_PRODUCT ||
      !HEX64.test(claims.host_id) ||
      !Number.isSafeInteger(claims.revision) ||
      claims.revision < 1 ||
      !Number.isSafeInteger(claims.issued_at) ||
      claims.issued_at < 0 ||
      !Number.isSafeInteger(claims.expires_at) ||
      claims.expires_at <= claims.issued_at
    ) {
      throw fail('license_invalid', 403)
    }
    checkSlotLimitValue(claims.slot_limit)
  } else {
    throw fail('license_invalid', 403)
  }

  if (claims.host_id !== hostId) throw fail('license_binding_mismatch', 403)
  if (now < claims.issued_at) throw fail('license_not_yet_valid', 403)
  if (!allowExpired && now >= claims.expires_at) throw fail('license_expired', 403)
  return claims
}

export function verifyCragGeminiSlotPermit(
  permitCode,
  entitlementClaims,
  publicKey,
  { expectedHostId, expectedVmId, expectedPayloadKeyId, now = Math.floor(Date.now() / 1000) } = {},
) {
  const trimmed = typeof permitCode === 'string' ? permitCode.trim() : ''
  const permit = verifyTokenEnvelope(trimmed, 'CRAGS1', 'CRAGS1\0', publicKey, MAX_SUBSCRIPTION_TOKEN_BYTES)
  exactKeys(permit, [
    'version',
    'product',
    'host_id',
    'seat',
    'vm_id',
    'machine_id_hash',
    'device_public_key',
    'payload_key_id',
    'wrapped_key',
  ])
  if (
    (permit.version !== 1 && permit.version !== 2) ||
    permit.product !== CRAG_GEMINI_PRODUCT ||
    !HEX64.test(permit.host_id) ||
    !Number.isSafeInteger(permit.seat) ||
    permit.seat < 1 ||
    !validVmId(permit.vm_id) ||
    !HEX64.test(permit.machine_id_hash) ||
    !HEX64.test(permit.payload_key_id)
  ) {
    throw fail('license_invalid', 403)
  }
  decodeBase64Url(permit.device_public_key, 32)
  exactKeys(permit.wrapped_key, ['ephemeral_public_key', 'nonce', 'ciphertext', 'tag'])
  decodeBase64Url(permit.wrapped_key.ephemeral_public_key, 32)
  decodeBase64Url(permit.wrapped_key.nonce, 12)
  decodeBase64Url(permit.wrapped_key.ciphertext, 32)
  decodeBase64Url(permit.wrapped_key.tag, 16)

  if (
    (expectedHostId && permit.host_id !== expectedHostId) ||
    (expectedVmId && permit.vm_id !== expectedVmId) ||
    permit.host_id !== entitlementClaims.host_id
  ) {
    throw fail('license_binding_mismatch', 403)
  }
  if (expectedPayloadKeyId && permit.payload_key_id !== expectedPayloadKeyId) {
    throw fail('license_payload_key_mismatch', 403)
  }

  if (entitlementClaims.version === 1) {
    if (!slotLimitAllows(entitlementClaims.slot_limit, permit.seat)) {
      throw fail('license_binding_mismatch', 403)
    }
  } else if (entitlementClaims.version === 2) {
    const permitSha = sha256Hex(trimmed)
    const inRoster = entitlementClaims.roster.some(
      (entry) => entry.seat === permit.seat && entry.permit_sha256 === permitSha,
    )
    if (!slotLimitAllows(entitlementClaims.slot_limit, permit.seat) || !inRoster) {
      throw fail('license_binding_mismatch', 403)
    }
  } else if (entitlementClaims.version === 3) {
    const liveLimit = effectiveGrantedSlots(entitlementClaims.grants, now)
    if (!liveLimit) throw fail('license_expired', 403)
    if (!slotLimitAllows(liveLimit, permit.seat)) throw fail('license_binding_mismatch', 403)
  } else {
    throw fail('license_invalid', 403)
  }
  return { permit, permit_sha256: sha256Hex(trimmed) }
}

export function cragGeminiSubscriptionPublicDirectory(projectRoot, dataDir = null) {
  const baseData = dataDir || process.env.KIN_DATA_DIR || path.join(projectRoot, 'src', 'data')
  return path.resolve(baseData, 'crag-gemini-subscription', 'public')
}

function fsyncDir(dir) {
  const fd = fs.openSync(dir, fs.constants.O_RDONLY | fs.constants.O_DIRECTORY | fs.constants.O_NOFOLLOW)
  try {
    fs.fsyncSync(fd)
  } finally {
    fs.closeSync(fd)
  }
}

function publishFile(file, value, mode, createOnly = false) {
  const dir = path.dirname(file)
  const temp = path.join(dir, `.${randomUUID()}.tmp`)
  const fd = fs.openSync(temp, 'wx', mode)
  try {
    fs.fchmodSync(fd, mode)
    fs.writeFileSync(fd, value)
    fs.fsyncSync(fd)
    if (createOnly) fs.linkSync(temp, file)
    else fs.renameSync(temp, file)
  } finally {
    fs.closeSync(fd)
    fs.rmSync(temp, { force: true })
    fsyncDir(dir)
  }
}

function removeFile(file) {
  fs.rmSync(file, { force: true })
  if (fs.existsSync(path.dirname(file))) fsyncDir(path.dirname(file))
}

function readOptionalFile(file, limit) {
  let fd
  try {
    fd = fs.openSync(file, fs.constants.O_RDONLY | fs.constants.O_NOFOLLOW | fs.constants.O_NONBLOCK)
    const st = fs.fstatSync(fd)
    if (!st.isFile() || st.size > limit) throw fail('license_invalid', 503)
    const buf = Buffer.alloc(st.size)
    if (st.size > 0 && fs.readSync(fd, buf, 0, buf.length, 0) !== buf.length) throw fail('license_invalid', 503)
    return new TextDecoder('utf-8', { fatal: true }).decode(buf)
  } catch (error) {
    if (error?.code === 'ENOENT') return null
    throw error
  } finally {
    if (fd !== undefined) fs.closeSync(fd)
  }
}

function resolveOrigin(origin) {
  const value = (origin || process.env.KIN_CRAG_GEMINI_AUTHORITY_URL || DEFAULT_AUTHORITY).trim()
  const normalized = value.replace(/\/+$/, '')
  if (
    normalized !== DEFAULT_AUTHORITY &&
    !/^https:\/\/[A-Za-z0-9.-]+(?::[1-9][0-9]{0,4})?(?:\/[A-Za-z0-9_-]+)*$/.test(normalized) &&
    !/^http:\/\/127\.0\.0\.1:[1-9][0-9]{0,4}(?:\/[A-Za-z0-9_-]+)*$/.test(normalized)
  ) {
    throw fail('license_unconfigured', 503)
  }
  return normalized
}

export function supportsCragGeminiWrapV2(capabilities) {
  return (
    Boolean(capabilities) &&
    typeof capabilities === 'object' &&
    capabilities.product === CRAG_GEMINI_PRODUCT &&
    Array.isArray(capabilities.wrap_profiles) &&
    capabilities.wrap_profiles.includes(2)
  )
}

export async function probeCragGeminiCapabilities(binPath, { execFileImpl = execFileAsync } = {}) {
  if (typeof binPath !== 'string' || !binPath.trim()) return null
  try {
    const result = await execFileImpl(binPath, ['--license-capabilities'], {
      timeout: 5000,
      maxBuffer: 65536,
      encoding: 'utf8',
      windowsHide: true,
    })
    const stdout = typeof result === 'string' ? result : result?.stdout
    if (typeof stdout !== 'string' || !stdout.trim()) return null
    const parsed = JSON.parse(stdout)
    return parsed && typeof parsed === 'object' && !Array.isArray(parsed) ? parsed : null
  } catch {
    return null
  }
}

export function createGeminiCragSubscription({
  projectRoot,
  dataDir = null,
  payloadDir = null,
  publicKeyPem = null,
  publicKeyFile = process.env.KIN_GEMINI_PUBLIC_KEY_FILE || null,
  expectedPublicKeySha256 = null,
  resolveAuthority = null,
  probeCapabilities = null,
  callHost,
  fetchImpl = globalThis.fetch,
  origin = null,
  machineIdFile = process.env.KIN_CRAG_HOST_ID_FILE || null,
  transientRetryDelayMs = DEFAULT_TRANSIENT_RETRY_DELAY_MS,
  expiryBackoffMs = EXPIRY_PROBE_BACKOFF_MS,
  expiryJitterRatio = 0.15,
} = {}) {
  const authorityOrigin = resolveOrigin(origin)
  const publicDir = cragGeminiSubscriptionPublicDirectory(projectRoot, dataDir)
  const baseDir = path.dirname(publicDir)
  const privateDir = path.join(baseDir, 'private')
  const hostIdFile = path.join(publicDir, 'host_id')
  const entitlementFile = path.join(publicDir, 'entitlement.code')
  const syncMarkerFile = path.join(publicDir, 'sync-pending')
  const credentialFile = path.join(privateDir, 'credential')
  const deferredReleaseFile = path.join(privateDir, 'deferred-releases.json')
  const AUTO_BIND_BACKOFF_MS = 30_000
  const autoBindBackoff = new Map()
  let deferredFlushBackoffUntil = 0
  let lastExpiryRefresh = null
  let consecutiveProbeFailures = 0
  let supportsKnownRevision = true
  let busy = false

  function resetExpiryRefreshBackoff() {
    lastExpiryRefresh = null
    consecutiveProbeFailures = 0
  }

  function nextExpiryBackoffMs(attempt, retryAfterSec = 0) {
    const ladder = Array.isArray(expiryBackoffMs) && expiryBackoffMs.length ? expiryBackoffMs : EXPIRY_PROBE_BACKOFF_MS
    const idx = Math.min(Math.max(0, attempt), ladder.length - 1)
    const base = applyJitter(ladder[idx], expiryJitterRatio)
    return retryAfterSec > 0 ? Math.max(base, retryAfterSec * 1000) : base
  }

  function resolvedPayloadDir() {
    return payloadDir || process.env.KIN_GEMINI_PAYLOAD_DIR || path.join(projectRoot, 'share', 'gemini', 'current')
  }

  async function probeSupportsWrapV2() {
    const binPath = path.join(resolvedPayloadDir(), 'craggemini')
    try {
      const caps =
        typeof probeCapabilities === 'function'
          ? await probeCapabilities(binPath)
          : await probeCragGeminiCapabilities(binPath)
      return supportsCragGeminiWrapV2(caps)
    } catch {
      return false
    }
  }

  function ensureStorage() {
    fs.mkdirSync(baseDir, { recursive: true, mode: 0o755 })
    fs.mkdirSync(publicDir, { recursive: true, mode: 0o755 })
    fs.mkdirSync(privateDir, { recursive: true, mode: 0o700 })
    fs.chmodSync(publicDir, 0o755)
    fs.chmodSync(privateDir, 0o700)
  }

  function resolveHostId(create = false) {
    if (create) ensureStorage()
    const saved = readOptionalFile(hostIdFile, 128)?.trim()
    if (saved) {
      if (!HEX64.test(saved)) throw fail('license_invalid', 503)
      return saved
    }
    let raw = null
    const machineIdCandidates = machineIdFile ? [machineIdFile] : [HOST_ID_MOUNT, '/etc/machine-id']
    for (const candidate of machineIdCandidates) {
      try {
        const text = fs.readFileSync(candidate, 'utf8').trim().toLowerCase().replaceAll('-', '')
        if (/^[a-f0-9]{32}$/.test(text) && !/^(0{32}|f{32})$/.test(text)) {
          raw = text
          break
        }
      } catch {}
    }
    const derived = raw
      ? sha256Hex(`${HOST_DOMAIN}${raw}`)
      : sha256Hex(`${HOST_DOMAIN}${randomBytes(16).toString('hex')}`)
    if (create) publishFile(hostIdFile, `${derived}\n`, 0o644, true)
    return derived
  }

  function resolveCredential(hostId, initialize = false) {
    ensureStorage()
    const saved = readOptionalFile(credentialFile, 128)?.trim()
    if (saved) {
      if (!validVoucher(`CRAGR1.${saved}`)) throw fail('license_invalid', 503)
      return saved
    }
    if (!initialize) throw fail('gemini_subscription_not_active', 409)
    const generated = randomBytes(32).toString('base64url')
    publishFile(credentialFile, `${generated}\n`, 0o600, true)
    if (!readOptionalFile(hostIdFile, 128)) {
      publishFile(hostIdFile, `${hostId}\n`, 0o644, true)
    }
    return generated
  }

  // Trust root priority (never self-attest from payloadDir/crag-license-public.pem):
  // 1. Explicit `publicKeyPem` option (in-process / test override).
  // 2. Operator-configured `publicKeyFile` (`KIN_GEMINI_PUBLIC_KEY_FILE`, read with O_NOFOLLOW)
  //    so authority key rotation works without rebuilding vm2api.
  // 3. Explicit `expectedPublicKeySha256` or the git-tracked pin in `deploy/payload.json`.
  function packageAuthority({ allowPinnedFallback = true } = {}) {
    if (resolveAuthority) return resolveAuthority()
    const dir = resolvedPayloadDir()
    const keyFile = typeof publicKeyFile === 'string' ? publicKeyFile.trim() : ''
    try {
      let trustedPem = publicKeyPem
      let pinnedSha = null
      if (!trustedPem && keyFile) {
        const filePem = readOptionalFile(keyFile, 4096)
        if (!filePem || !filePem.trim()) throw fail('gemini_subscription_package_unready', 409)
        trustedPem = filePem
      }
      if (!trustedPem) {
        pinnedSha = expectedPublicKeySha256 ?? readPinnedCragGeminiPublicKeySha256(projectRoot)
        if (!pinnedSha) throw fail('gemini_subscription_package_unready', 409)
      }
      return readCragGeminiPackageAuthority(dir, trustedPem, { expectedPublicKeySha256: pinnedSha })
    } catch {
      if (
        allowPinnedFallback &&
        !fs.existsSync(dir) &&
        !payloadDir &&
        !process.env.KIN_GEMINI_PAYLOAD_DIR &&
        !publicKeyPem &&
        !keyFile &&
        !expectedPublicKeySha256
      ) {
        const pinned = readPinnedCragGeminiAuthority(projectRoot)
        if (pinned) return pinned
      }
      throw fail('gemini_subscription_package_unready', 409)
    }
  }

  function resolveGrantAuthority() {
    try {
      return packageAuthority({ allowPinnedFallback: true })
    } catch {
      if (resolveAuthority) return null
      if (publicKeyPem) {
        try {
          return { publicKey: createPublicKey(publicKeyPem) }
        } catch {
          return null
        }
      }
      const keyFile = typeof publicKeyFile === 'string' ? publicKeyFile.trim() : ''
      if (keyFile) {
        try {
          const pem = readOptionalFile(keyFile, 4096)
          if (pem && pem.trim()) return { publicKey: createPublicKey(pem) }
        } catch {
          return null
        }
        return null
      }
      if (expectedPublicKeySha256) return null
      return readPinnedCragGeminiAuthority(projectRoot)
    }
  }

  async function ensurePackageAuthority() {
    try {
      return packageAuthority()
    } catch (error) {
      if (error?.code !== 'gemini_subscription_package_unready' || typeof callHost !== 'function') {
        throw error
      }
      try {
        await callHost('ensure-payload', {})
      } catch {
        throw error
      }
      return packageAuthority()
    }
  }

  function readLocalEntitlement(authority) {
    const hostId = readOptionalFile(hostIdFile, 128)?.trim()
    const code = readOptionalFile(entitlementFile, MAX_HOST_ENTITLEMENT_BYTES + 1)?.trim()
    if (!hostId || !code) return null
    const claims = verifyCragGeminiHostEntitlement(code, hostId, authority.publicKey, { allowExpired: true })
    return { hostId, code, claims }
  }

  async function callAuthority(
    action,
    hostId,
    credential,
    body,
    { extraHeaders = null, retryTransient = RETRYABLE_READ_ACTIONS.has(action) } = {},
  ) {
    if (action === 'bind' || payloadContainsMachineCodeGemini(body)) {
      throw fail('machine_code_upload_disabled', 403)
    }
    const maxAttempts = retryTransient ? 2 : 1
    let status = 502
    let code = null
    let requestId = null
    let retryAfterSec = 0
    for (let attempt = 1; attempt <= maxAttempts; attempt++) {
      status = 502
      code = null
      requestId = null
      retryAfterSec = 0
      let transientFailure = false
      try {
        const headers = {
          'content-type': 'application/json',
          accept: 'application/json',
          ...(extraHeaders && typeof extraHeaders === 'object' ? extraHeaders : {}),
        }
        if (credential) headers.authorization = `Bearer ${credential}`
        const response = await fetchImpl(`${authorityOrigin}/v1/host-subscriptions/${action}`, {
          method: 'POST',
          redirect: 'error',
          cache: 'no-store',
          signal: AbortSignal.timeout(10_000),
          headers,
          body: JSON.stringify(action === 'migrate' ? body : { host_id: hostId, ...body }),
        })
        status = response.status
        requestId = response.headers.get('x-request-id') || null
        retryAfterSec = parseRetryAfterSec(response.headers.get('retry-after'))
        if (RETRYABLE_HTTP_STATUSES.has(status)) {
          transientFailure = true
        }
        const json = await response.json()
        if (response.ok && json?.ok === true && json.data && typeof json.data === 'object') {
          return json.data
        }
        if (json?.ok === false && typeof json.error?.code === 'string' && AUTHORITY_ERRORS.has(json.error.code)) {
          code = json.error.code
        }
      } catch {
        // Transport failure
        transientFailure = !code
      }
      if (attempt < maxAttempts && transientFailure && !code) {
        const delayMs =
          retryAfterSec > 0
            ? Math.min(MAX_TRANSIENT_RETRY_DELAY_MS, retryAfterSec * 1000)
            : applyJitter(transientRetryDelayMs, 0.2)
        await sleepMs(delayMs)
        continue
      }
      break
    }
    const extra = { authorityRequestId: requestId, ...(retryAfterSec > 0 ? { retryAfterSec } : {}) }
    if (code) throw fail(code, AUTHORITY_ERRORS.get(code) || status, extra)
    throw fail('gemini_subscription_authority_unavailable', 502, extra)
  }

  async function callAuthorityWithRecovery(
    action,
    hostId,
    credential,
    body,
    local,
    allowRecovery = true,
    callOptions = {},
  ) {
    try {
      return await callAuthority(action, hostId, credential, body, callOptions)
    } catch (error) {
      if (error?.code !== 'auth_forbidden' || !allowRecovery || !credential) throw error
      if (!local) {
        error.recovery = 'host_id_collision'
        throw error
      }
      const replacement = randomBytes(32).toString('base64url')
      try {
        await callAuthority('recover', hostId, replacement, { entitlement: local.code })
      } catch (recoveryError) {
        error.recovery =
          recoveryError?.code === 'auth_forbidden'
            ? 'host_id_collision'
            : recoveryError?.code === 'gemini_subscription_authority_unavailable'
              ? 'unavailable'
              : 'failed'
        throw error
      }
      ensureStorage()
      publishFile(credentialFile, `${replacement}\n`, 0o600)
      return callAuthority(action, hostId, replacement, body, callOptions)
    }
  }

  function rebuildLocalIdentity() {
    ensureStorage()
    const nextHostId = sha256Hex(`${HOST_DOMAIN}${randomBytes(16).toString('hex')}`)
    removeFile(entitlementFile)
    removeFile(syncMarkerFile)
    removeFile(credentialFile)
    removeFile(deferredReleaseFile)
    publishFile(hostIdFile, `${nextHostId}\n`, 0o644)
    autoBindBackoff.clear()
    deferredFlushBackoffUntil = 0
    resetExpiryRefreshBackoff()
    return nextHostId
  }

  function hasDeferredReleases() {
    return fs.existsSync(deferredReleaseFile)
  }

  function readDeferredReleases(hostId) {
    const raw = readOptionalFile(deferredReleaseFile, MAX_DEFERRED_RELEASE_BYTES)
    if (raw === null) return []
    let saved
    try {
      saved = JSON.parse(raw)
    } catch {
      throw fail('gemini_subscription_invalid_reclaim', 409)
    }
    if (
      !saved ||
      typeof saved !== 'object' ||
      Array.isArray(saved) ||
      saved.version !== 1 ||
      Object.keys(saved).length !== 3 ||
      !HEX64.test(saved.host_id) ||
      !Array.isArray(saved.entries) ||
      saved.entries.length > MAX_DEFERRED_RELEASES
    ) {
      throw fail('gemini_subscription_invalid_reclaim', 409)
    }
    if (saved.host_id !== hostId) {
      throw fail('gemini_subscription_invalid_reclaim', 409)
    }
    const seen = new Set()
    for (const entry of saved.entries) {
      if (
        !entry ||
        typeof entry !== 'object' ||
        Array.isArray(entry) ||
        Object.keys(entry).length !== 3 ||
        !validVmId(entry.vm_id) ||
        !HEX64.test(entry.permit_sha256) ||
        !Number.isSafeInteger(entry.queued_at) ||
        entry.queued_at < 0 ||
        seen.has(entry.permit_sha256)
      ) {
        throw fail('gemini_subscription_invalid_reclaim', 409)
      }
      seen.add(entry.permit_sha256)
    }
    return saved.entries
  }

  function writeDeferredReleases(hostId, entries) {
    if (entries.length) {
      ensureStorage()
      publishFile(deferredReleaseFile, `${JSON.stringify({ version: 1, host_id: hostId, entries })}\n`, 0o600)
    } else if (fs.existsSync(deferredReleaseFile)) {
      removeFile(deferredReleaseFile)
    }
  }

  function saveDeferredRelease(hostId, vmId, permitSha) {
    if (!HEX64.test(hostId) || !validVmId(vmId) || !HEX64.test(permitSha)) {
      throw fail('gemini_subscription_invalid_reclaim', 409)
    }
    const entries = readDeferredReleases(hostId)
    const index = entries.findIndex((entry) => entry.permit_sha256 === permitSha)
    if (index >= 0 && entries[index].vm_id !== vmId) {
      throw fail('gemini_subscription_invalid_reclaim', 409)
    }
    const entry = {
      vm_id: vmId,
      permit_sha256: permitSha,
      queued_at: index >= 0 ? entries[index].queued_at : Math.floor(Date.now() / 1000),
    }
    if (index >= 0) {
      entries[index] = entry
    } else {
      if (entries.length >= MAX_DEFERRED_RELEASES) {
        throw fail('gemini_subscription_reclaim_limit', 409)
      }
      entries.push(entry)
    }
    writeDeferredReleases(hostId, entries)
  }

  function removeDeferredRelease(hostId, vmId, permitSha) {
    const entries = readDeferredReleases(hostId)
    writeDeferredReleases(
      hostId,
      entries.filter((entry) => entry.vm_id !== vmId || entry.permit_sha256 !== permitSha),
    )
  }

  function countDeferredReleases(hostId) {
    if (!hasDeferredReleases()) return 0
    try {
      const targetHostId = hostId || readOptionalFile(hostIdFile, 128)?.trim() || null
      if (!targetHostId || !HEX64.test(targetHostId)) return 0
      return readDeferredReleases(targetHostId).length
    } catch {
      return 0
    }
  }

  async function withLock(fn) {
    if (busy) throw fail('gemini_subscription_busy', 409)
    busy = true
    try {
      return await fn()
    } finally {
      busy = false
    }
  }

  function canAutoBindLocal() {
    if (fs.existsSync(syncMarkerFile)) return null
    let authority
    try {
      authority = packageAuthority()
    } catch {
      return null
    }
    let local
    try {
      local = readLocalEntitlement(authority)
    } catch {
      return null
    }
    if (!local) return null
    const now = Math.floor(Date.now() / 1000)
    const { claims } = local
    if (now < claims.issued_at || now >= claims.expires_at) return null
    if (claims.version === 2) {
      const cap = claims.slot_limit === 'unlimited' ? 10_000 : Math.min(claims.slot_limit, 10_000)
      if (claims.roster.length >= cap) return null
    } else if (claims.version === 3) {
      if (!effectiveGrantedSlots(claims.grants, now)) return null
    }
    return { authority, local }
  }

  function needsAutoSeatBind(env, { payloadMode = null } = {}) {
    if (!env || typeof env.id !== 'string' || !env.id) return false
    if (env.auth_method === 'api_key' || env.auth_state === 'disabled') return false
    const isCragSub =
      payloadMode === 'crag_subscription' ||
      env.payload_mode === 'crag_subscription' ||
      env.crag_license?.seat_required === true
    if (!isCragSub) return false
    if (env.crag_license?.valid === true) return false
    if (env.crag_license?.code && !RECOVERABLE_GEMINI_SEAT_CODES.has(env.crag_license.code)) return false
    return true
  }

  function formatStatus({ hostId, authority, local, remote = null, credentialRecovery = null }) {
    const now = Math.floor(Date.now() / 1000)
    const syncPending = fs.existsSync(syncMarkerFile)
    const reclaimPendingCount = countDeferredReleases(local?.hostId ?? hostId)
    if (!local) {
      return {
        configured: Boolean(authority),
        active: false,
        product: CRAG_GEMINI_PRODUCT,
        host_id: hostId,
        sync_pending: syncPending,
        issuer_public_key_id: authority?.issuerId ?? null,
        payload_key_id: authority?.payloadKeyId ?? null,
        version: null,
        revision: null,
        issued_at: null,
        expires_at: null,
        slot_limit: 0,
        used_slots: 0,
        available_slots: 0,
        reclaim_supported: false,
        reclaim_pending_count: reclaimPendingCount,
        ...(credentialRecovery ? { credential_recovery: credentialRecovery } : {}),
      }
    }
    const { claims } = local
    const active = !syncPending && now >= claims.issued_at && now < claims.expires_at
    let slotLimit = claims.slot_limit
    let usedSlots = remote?.used_slots ?? null
    let availableSlots = remote?.available_slots ?? null
    if (claims.version === 2) {
      usedSlots = claims.roster.length
      const cap = claims.slot_limit === 'unlimited' ? 10_000 : Math.min(claims.slot_limit, 10_000)
      availableSlots = active ? Math.max(0, cap - usedSlots) : 0
    } else if (claims.version === 3) {
      slotLimit = effectiveGrantedSlots(claims.grants, now) ?? 0
    }
    return {
      configured: true,
      active,
      product: CRAG_GEMINI_PRODUCT,
      host_id: local.hostId,
      sync_pending: syncPending,
      issuer_public_key_id: authority.issuerId,
      payload_key_id: authority.payloadKeyId,
      version: claims.version,
      revision: claims.revision,
      issued_at: claims.issued_at,
      expires_at: claims.expires_at,
      slot_limit: slotLimit,
      used_slots: usedSlots,
      available_slots: availableSlots,
      reclaim_supported: claims.version === 2,
      reclaim_pending_count: reclaimPendingCount,
      ...(Array.isArray(remote?.quota_grants) ? { quota_grants: remote.quota_grants } : {}),
      ...(credentialRecovery ? { credential_recovery: credentialRecovery } : {}),
    }
  }

  async function syncFromAuthorityLocked(authority, { allowKnownRevision = false, retryTransient = true } = {}) {
    const hostId = resolveHostId(false)
    let local = null
    try {
      local = readLocalEntitlement(authority)
    } catch {
      local = null
    }
    const pendingSync = fs.existsSync(syncMarkerFile)
    const rawCred = readOptionalFile(credentialFile, 128)?.trim()
    let cred = rawCred && validVoucher(`CRAGR1.${rawCred}`) ? rawCred : null

    // Bootstrap path: no local entitlement and no pending sync. Probe Authority by
    // host_id (with optional credential) so direct-credited or admin-migrated
    // CRAGGemini hosts automatically pull their signed CRAGH2 entitlement and bind
    // a random local device credential on first sync.
    if (!local && !pendingSync) {
      try {
        const data = await callAuthority('status', hostId, cred, {}, { retryTransient })
        if (typeof data?.entitlement === 'string' && data.entitlement.trim()) {
          const trimmed = data.entitlement.trim()
          const nextClaims = verifyCragGeminiHostEntitlement(trimmed, hostId, authority.publicKey, {
            allowExpired: true,
          })
          ensureStorage()
          resolveHostId(true)
          publishFile(entitlementFile, `${trimmed}\n`, 0o644)
          resetExpiryRefreshBackoff()
          local = { hostId, code: trimmed, claims: nextClaims }
          if (!cred) {
            cred = resolveCredential(hostId, true)
            await callAuthority('recover', hostId, cred, { entitlement: trimmed }).catch(() => {})
          }
          return { hostId, local, remote: data, clearedOrphan: false }
        }
        return { hostId, local: null, remote: null, clearedOrphan: false }
      } catch (error) {
        if (
          error?.code === 'not_found' ||
          error?.code === 'auth_forbidden' ||
          error?.code === 'host_subscription_inactive'
        ) {
          return {
            hostId,
            local: null,
            remote: null,
            clearedOrphan: false,
            credentialRecovery: error?.code === 'auth_forbidden' ? 'host_id_collision' : null,
          }
        }
        throw error
      }
    }

    if (!cred) {
      if (pendingSync && !local) {
        removeFile(syncMarkerFile)
        autoBindBackoff.clear()
        return { hostId, local: null, remote: null, clearedOrphan: true }
      }
      if (local) {
        // Local signed entitlement survived without a local credential: self-recover.
        cred = resolveCredential(hostId, true)
        try {
          await callAuthority('recover', hostId, cred, { entitlement: local.code })
        } catch {
          return { hostId, local, remote: null, clearedOrphan: false }
        }
      } else {
        return { hostId, local, remote: null, clearedOrphan: false }
      }
    }

    try {
      let data
      const knownRevision =
        allowKnownRevision && supportsKnownRevision && local && Number.isSafeInteger(local.claims?.revision)
          ? local.claims.revision
          : undefined
      if (knownRevision !== undefined) {
        try {
          data = await callAuthorityWithRecovery(
            'status',
            hostId,
            cred,
            { known_revision: knownRevision },
            local,
            true,
            { retryTransient },
          )
        } catch (krError) {
          if (krError?.code !== 'invalid_request') throw krError
          supportsKnownRevision = false
          data = await callAuthorityWithRecovery('status', hostId, cred, {}, local, true, { retryTransient })
        }
      } else {
        data = await callAuthorityWithRecovery('status', hostId, cred, {}, local, true, { retryTransient })
      }
      if (data?.unchanged === true && local && data.revision === local.claims.revision) {
        if (pendingSync) {
          removeFile(syncMarkerFile)
          autoBindBackoff.clear()
        }
        return { hostId, local, remote: null, clearedOrphan: false, unchanged: true }
      }
      if (typeof data?.entitlement === 'string' && data.entitlement.trim()) {
        const trimmed = data.entitlement.trim()
        const nextClaims = verifyCragGeminiHostEntitlement(trimmed, hostId, authority.publicKey, {
          allowExpired: true,
        })
        if (local && nextClaims.revision < local.claims.revision) {
          throw fail('gemini_subscription_invalid_entitlement', 502)
        }
        if (!local || nextClaims.revision > local.claims.revision || trimmed !== local.code) {
          publishFile(entitlementFile, `${trimmed}\n`, 0o644)
          resetExpiryRefreshBackoff()
          local = { hostId, code: trimmed, claims: nextClaims }
        }
      }
      if (pendingSync) {
        removeFile(syncMarkerFile)
        autoBindBackoff.clear()
      }
      return { hostId, local, remote: data, clearedOrphan: false }
    } catch (error) {
      if (
        pendingSync &&
        !local &&
        (error?.code === 'not_found' ||
          error?.code === 'host_subscription_inactive' ||
          error?.code === 'auth_forbidden')
      ) {
        removeFile(syncMarkerFile)
        autoBindBackoff.clear()
        return {
          hostId,
          local: null,
          remote: null,
          clearedOrphan: true,
          credentialRecovery: error?.code === 'auth_forbidden' ? 'host_id_collision' : null,
        }
      }
      if (error?.code === 'auth_forbidden' && error?.recovery && local) {
        return { hostId, local, remote: null, clearedOrphan: false, credentialRecovery: error.recovery }
      }
      throw error
    }
  }

  async function flushDeferredReleasesLocked(
    authority,
    { hostId = null, local = undefined, remote = null, cred = null, authoritySynced = false, bestEffort = false } = {},
  ) {
    let resolvedHostId = hostId || resolveHostId(false)
    let currentLocal = local
    let currentRemote = remote
    let credentialRecovery = null
    let synced = authoritySynced
    if (!hasDeferredReleases()) {
      return {
        hostId: resolvedHostId,
        local: currentLocal === undefined ? readLocalEntitlement(authority) : currentLocal,
        remote: currentRemote,
        credentialRecovery,
        releasedCount: 0,
        remainingCount: 0,
      }
    }
    const entries = readDeferredReleases(resolvedHostId)
    if (!entries.length) {
      writeDeferredReleases(resolvedHostId, [])
      return {
        hostId: resolvedHostId,
        local: currentLocal === undefined ? readLocalEntitlement(authority) : currentLocal,
        remote: currentRemote,
        credentialRecovery,
        releasedCount: 0,
        remainingCount: 0,
      }
    }
    if (currentLocal === undefined) {
      try {
        currentLocal = readLocalEntitlement(authority)
      } catch {
        currentLocal = null
      }
    }

    const syncOnce = async () => {
      if (synced) return
      const res = await syncFromAuthorityLocked(authority)
      resolvedHostId = res.hostId
      currentLocal = res.local
      currentRemote = res.remote
      credentialRecovery = res.credentialRecovery ?? null
      synced = true
    }

    const resolveActiveCred = async () => {
      const rawCred = readOptionalFile(credentialFile, 128)?.trim()
      if (rawCred && validVoucher(`CRAGR1.${rawCred}`)) return rawCred
      if (cred && validVoucher(`CRAGR1.${cred}`)) return cred
      if (!currentLocal) throw fail('gemini_subscription_not_active', 409)
      const generated = resolveCredential(resolvedHostId, true)
      await callAuthority('recover', resolvedHostId, generated, { entitlement: currentLocal.code })
      return generated
    }

    let releasedCount = 0
    try {
      if (!currentLocal || currentLocal.claims.version !== 2) {
        await syncOnce()
        if (credentialRecovery) {
          return {
            hostId: resolvedHostId,
            local: currentLocal,
            remote: currentRemote,
            credentialRecovery,
            releasedCount: 0,
            remainingCount: readDeferredReleases(resolvedHostId).length,
          }
        }
        if (!currentLocal || currentLocal.claims.version !== 2) {
          writeDeferredReleases(resolvedHostId, [])
          deferredFlushBackoffUntil = 0
          return {
            hostId: resolvedHostId,
            local: currentLocal,
            remote: currentRemote,
            credentialRecovery,
            releasedCount: 0,
            remainingCount: 0,
          }
        }
      }

      for (const entry of entries) {
        if (!currentLocal.claims.roster.some((item) => item.permit_sha256 === entry.permit_sha256)) {
          if (!synced) {
            await syncOnce()
            if (credentialRecovery) break
            if (!currentLocal || currentLocal.claims.version !== 2) {
              writeDeferredReleases(resolvedHostId, [])
              break
            }
          }
          if (!currentLocal.claims.roster.some((item) => item.permit_sha256 === entry.permit_sha256)) {
            removeDeferredRelease(resolvedHostId, entry.vm_id, entry.permit_sha256)
            continue
          }
        }

        const activeCred = await resolveActiveCred()
        let data
        try {
          data = await callAuthorityWithRecovery(
            'release',
            resolvedHostId,
            activeCred,
            { vm_id: entry.vm_id, permit_sha256: entry.permit_sha256 },
            currentLocal,
          )
        } catch (error) {
          if (error?.code === 'not_found' && !synced) {
            await syncOnce()
            if (
              !credentialRecovery &&
              (!currentLocal ||
                currentLocal.claims.version !== 2 ||
                !currentLocal.claims.roster.some((item) => item.permit_sha256 === entry.permit_sha256))
            ) {
              removeDeferredRelease(resolvedHostId, entry.vm_id, entry.permit_sha256)
              continue
            }
          }
          throw error
        }

        const nextClaims = verifyCragGeminiHostEntitlement(data.entitlement, resolvedHostId, authority.publicKey, {
          allowExpired: true,
        })
        if (
          nextClaims.version !== 2 ||
          nextClaims.revision < currentLocal.claims.revision ||
          nextClaims.roster.some((item) => item.permit_sha256 === entry.permit_sha256)
        ) {
          throw fail('gemini_subscription_invalid_entitlement', 502)
        }
        const trimmedEntitlement = data.entitlement.trim()
        publishFile(entitlementFile, `${trimmedEntitlement}\n`, 0o644)
        currentLocal = { hostId: resolvedHostId, code: trimmedEntitlement, claims: nextClaims }
        currentRemote = data
        removeDeferredRelease(resolvedHostId, entry.vm_id, entry.permit_sha256)
        releasedCount += 1
        autoBindBackoff.clear()
      }

      const remainingCount = hasDeferredReleases() ? readDeferredReleases(resolvedHostId).length : 0
      if (remainingCount === 0) deferredFlushBackoffUntil = 0
      return {
        hostId: resolvedHostId,
        local: currentLocal,
        remote: currentRemote,
        credentialRecovery,
        releasedCount,
        remainingCount,
      }
    } catch (error) {
      deferredFlushBackoffUntil = Date.now() + AUTO_BIND_BACKOFF_MS
      if (bestEffort) {
        let remainingCount = 0
        try {
          remainingCount = hasDeferredReleases() ? readDeferredReleases(resolvedHostId).length : 0
        } catch {
          remainingCount = entries.length
        }
        return {
          hostId: resolvedHostId,
          local: currentLocal,
          remote: currentRemote,
          credentialRecovery,
          releasedCount,
          remainingCount,
          error,
        }
      }
      throw error
    }
  }

  async function flushDeferredReleases({ bestEffort = false } = {}) {
    if (!hasDeferredReleases()) return { releasedCount: 0, remainingCount: 0 }
    return withLock(async () => {
      if (!hasDeferredReleases()) return { releasedCount: 0, remainingCount: 0 }
      let authority
      try {
        authority = await ensurePackageAuthority()
      } catch (error) {
        deferredFlushBackoffUntil = Date.now() + AUTO_BIND_BACKOFF_MS
        if (bestEffort) return { releasedCount: 0, remainingCount: countDeferredReleases(null), error }
        throw error
      }
      return flushDeferredReleasesLocked(authority, { bestEffort })
    })
  }

  return {
    publicDir,

    purchaseDeviceId() {
      return resolveHostId(true)
    },

    hasSyncPending() {
      return fs.existsSync(syncMarkerFile)
    },

    hasDeferredReleases() {
      return hasDeferredReleases()
    },

    async recover() {
      if (!fs.existsSync(syncMarkerFile) && !hasDeferredReleases()) {
        return { recovered: false, pending: false }
      }
      return withLock(async () => {
        if (!fs.existsSync(syncMarkerFile) && !hasDeferredReleases()) {
          return { recovered: false, pending: false }
        }
        let authority
        try {
          authority = await ensurePackageAuthority()
        } catch {
          return { recovered: false, pending: true }
        }
        const synced = await syncFromAuthorityLocked(authority)
        const flushed = await flushDeferredReleasesLocked(authority, {
          hostId: synced.hostId,
          local: synced.local,
          remote: synced.remote,
          authoritySynced: true,
          bestEffort: true,
        })
        const status = formatStatus({
          hostId: flushed.hostId,
          authority,
          local: flushed.local,
          remote: flushed.remote,
          credentialRecovery: flushed.credentialRecovery ?? synced.credentialRecovery ?? null,
        })
        const stillPending = fs.existsSync(syncMarkerFile) || hasDeferredReleases()
        if (synced.clearedOrphan) {
          return { recovered: !stillPending, ...(stillPending ? { pending: true } : {}), cleared_orphan: true, status }
        }
        return {
          recovered: !stillPending,
          ...(stillPending ? { pending: true } : {}),
          ...(flushed.releasedCount > 0 ? { released_count: flushed.releasedCount } : {}),
          status,
        }
      })
    },

    async refreshExpiredEntitlement() {
      if (busy || fs.existsSync(syncMarkerFile) || !fs.existsSync(entitlementFile)) {
        return { refreshed: false }
      }
      let authority
      let local
      try {
        authority = packageAuthority()
        local = readLocalEntitlement(authority)
      } catch {
        return { refreshed: false }
      }
      const nowMs = Date.now()
      if (!local) return { refreshed: false }
      if (local.claims.expires_at * 1000 > nowMs) {
        if (lastExpiryRefresh || consecutiveProbeFailures) resetExpiryRefreshBackoff()
        return { refreshed: false }
      }
      let attempt = 0
      if (lastExpiryRefresh?.code === local.code) {
        if (nowMs < lastExpiryRefresh.retryAfter) {
          return { refreshed: false }
        }
        attempt = lastExpiryRefresh.attempt
      }
      lastExpiryRefresh = {
        code: local.code,
        attempt: attempt + 1,
        retryAfter: nowMs + nextExpiryBackoffMs(attempt),
      }
      try {
        return await withLock(async () => {
          if (fs.existsSync(syncMarkerFile)) return { refreshed: false }
          const synced = await syncFromAuthorityLocked(authority, {
            allowKnownRevision: true,
            retryTransient: false,
          })
          const status = formatStatus({
            hostId: synced.hostId,
            authority,
            local: synced.local,
            remote: synced.remote,
            credentialRecovery: synced.credentialRecovery ?? null,
          })
          if (status.active) {
            resetExpiryRefreshBackoff()
            autoBindBackoff.clear()
            return { refreshed: true, status }
          }
          consecutiveProbeFailures = 0
          return { refreshed: false, status }
        })
      } catch (error) {
        consecutiveProbeFailures += 1
        // Allow one transient failure with a grace retry at the first step before escalating backoff.
        const backoffStep = consecutiveProbeFailures === 1 ? 0 : attempt
        lastExpiryRefresh = {
          code: local.code,
          attempt: backoffStep + 1,
          retryAfter: Date.now() + nextExpiryBackoffMs(backoffStep, error?.retryAfterSec || 0),
        }
        throw error
      }
    },

    async status({ sync = false } = {}) {
      let authority = null
      try {
        authority = sync ? await ensurePackageAuthority() : packageAuthority()
      } catch {
        return formatStatus({ hostId: readOptionalFile(hostIdFile, 128)?.trim() || null, authority: null, local: null })
      }
      if (sync) {
        return withLock(async () => {
          const synced = await syncFromAuthorityLocked(authority)
          const flushed = await flushDeferredReleasesLocked(authority, {
            hostId: synced.hostId,
            local: synced.local,
            remote: synced.remote,
            authoritySynced: true,
            bestEffort: true,
          })
          return formatStatus({
            hostId: flushed.hostId,
            authority,
            local: flushed.local,
            remote: flushed.remote,
            credentialRecovery: flushed.credentialRecovery ?? synced.credentialRecovery ?? null,
          })
        })
      }
      const hostId = resolveHostId(false)
      const local = readLocalEntitlement(authority)
      return formatStatus({ hostId, authority, local, remote: null })
    },

    async redeem(redemptionCode) {
      const code = typeof redemptionCode === 'string' ? redemptionCode.trim() : ''
      if (!validVoucher(code)) throw fail('gemini_subscription_invalid_voucher', 400)
      return withLock(async () => {
        const authority = await ensurePackageAuthority()
        const hostId = resolveHostId(true)
        const cred = resolveCredential(hostId, true)
        const previous = readLocalEntitlement(authority)
        publishFile(syncMarkerFile, 'pending\n', 0o644)
        try {
          const data = await callAuthorityWithRecovery(
            'redeem',
            hostId,
            cred,
            {
              redemption_code: code,
              issuer_public_key_id: authority.issuerId,
              payload_key_id: authority.payloadKeyId,
            },
            previous,
          )
          const claims = verifyCragGeminiHostEntitlement(data.entitlement, hostId, authority.publicKey, {
            allowExpired: true,
          })
          if (previous && claims.revision < previous.claims.revision) {
            throw fail('gemini_subscription_invalid_entitlement', 502)
          }
          publishFile(entitlementFile, `${data.entitlement}\n`, 0o644)
          removeFile(syncMarkerFile)
          resetExpiryRefreshBackoff()
          autoBindBackoff.clear()
          return formatStatus({ hostId, authority, local: { hostId, code: data.entitlement, claims }, remote: data })
        } catch (error) {
          if (error?.code !== 'gemini_subscription_authority_unavailable') {
            removeFile(syncMarkerFile)
          }
          throw error
        }
      })
    },

    async redeemRenewal(redemptionCode) {
      return this.redeem(redemptionCode)
    },

    async renewalProof() {
      const authority = await ensurePackageAuthority()
      const hostId = resolveHostId(false)
      const local = readLocalEntitlement(authority)
      if (!local) throw fail('host_subscription_inactive', 409)
      const cred = resolveCredential(hostId, false)
      const data = await callAuthorityWithRecovery('renewal-proof', hostId, cred, {}, local)
      const proof = data?.proof
      if (typeof proof !== 'string' || proof.length > 2048 || !RENEWAL_PROOF_RE.test(proof)) {
        throw fail('gemini_subscription_invalid_entitlement', 502)
      }
      return proof
    },

    async orders({ limit = 50, offset = 0 } = {}) {
      const safeLimit = Number.isInteger(limit) && limit >= 1 && limit <= 200 ? limit : 50
      const safeOffset = Number.isInteger(offset) && offset >= 0 && offset <= 1_000_000 ? offset : 0
      const hostId = resolveHostId(false)
      const readAuthState = () => {
        const rawCred = readOptionalFile(credentialFile, 128)?.trim()
        const cred = rawCred && validVoucher(`CRAGR1.${rawCred}`) ? rawCred : null
        let local = null
        try {
          local = readLocalEntitlement(packageAuthority())
        } catch {
          local = null
        }
        return { cred, local }
      }
      const bootstrapCredential = async () => {
        try {
          const authority = await ensurePackageAuthority()
          await withLock(() => syncFromAuthorityLocked(authority))
        } catch {
          // Best-effort credential bootstrap; fall through to authority call for exact error.
        }
      }
      let { cred, local } = readAuthState()
      if (!cred) {
        await bootstrapCredential()
        ;({ cred, local } = readAuthState())
      }
      let data
      try {
        data = await callAuthorityWithRecovery('orders', hostId, cred, { limit: safeLimit, offset: safeOffset }, local)
      } catch (error) {
        if (error?.code !== 'auth_forbidden') throw error
        await bootstrapCredential()
        ;({ cred, local } = readAuthState())
        data = await callAuthorityWithRecovery('orders', hostId, cred, { limit: safeLimit, offset: safeOffset }, local)
      }
      return {
        host_id: typeof data.host_id === 'string' ? data.host_id : hostId,
        product: typeof data.product === 'string' ? data.product : CRAG_GEMINI_PRODUCT,
        orders: Array.isArray(data.orders) ? data.orders : [],
        vouchers: Array.isArray(data.vouchers) ? data.vouchers : [],
        total: Number.isSafeInteger(data.total) ? data.total : 0,
        limit: Number.isSafeInteger(data.limit) ? data.limit : safeLimit,
        offset: Number.isSafeInteger(data.offset) ? data.offset : safeOffset,
      }
    },

    async claimByOrder(orderId) {
      const trimmed = typeof orderId === 'string' ? orderId.trim() : ''
      if (!ORDER_ID_RE.test(trimmed)) throw fail('invalid_request', 400)
      return withLock(async () => {
        const authority = await ensurePackageAuthority()
        let hostId = resolveHostId(true)
        let previous = readLocalEntitlement(authority)
        let cred = resolveCredential(hostId, true)
        publishFile(syncMarkerFile, 'pending\n', 0o644)
        try {
          let data
          try {
            data = await callAuthorityWithRecovery(
              'claim-by-order',
              hostId,
              cred,
              {
                order_id: trimmed,
                issuer_public_key_id: authority.issuerId,
                payload_key_id: authority.payloadKeyId,
              },
              previous,
            )
          } catch (error) {
            if (error?.code !== 'auth_forbidden' || error?.recovery !== 'host_id_collision' || previous) {
              throw error
            }
            hostId = rebuildLocalIdentity()
            previous = null
            cred = resolveCredential(hostId, true)
            publishFile(syncMarkerFile, 'pending\n', 0o644)
            data = await callAuthority('claim-by-order', hostId, cred, {
              order_id: trimmed,
              issuer_public_key_id: authority.issuerId,
              payload_key_id: authority.payloadKeyId,
            })
          }
          const claims = verifyCragGeminiHostEntitlement(data.entitlement, hostId, authority.publicKey, {
            allowExpired: true,
          })
          if (previous && claims.revision < previous.claims.revision) {
            throw fail('gemini_subscription_invalid_entitlement', 502)
          }
          publishFile(entitlementFile, `${data.entitlement}\n`, 0o644)
          removeFile(syncMarkerFile)
          resetExpiryRefreshBackoff()
          autoBindBackoff.clear()
          return formatStatus({ hostId, authority, local: { hostId, code: data.entitlement, claims }, remote: data })
        } catch (error) {
          if (error?.code !== 'gemini_subscription_authority_unavailable') {
            removeFile(syncMarkerFile)
          }
          throw error
        }
      })
    },

    async migrate(fromHostInput, proofInput) {
      const trimmed = typeof fromHostInput === 'string' ? fromHostInput.trim().toLowerCase() : ''
      const fromHostId = HEX64.test(trimmed) ? trimmed : uuidToHostId(trimmed)
      if (!fromHostId) throw fail('invalid_request', 400)
      const proofObj =
        typeof proofInput === 'string'
          ? { proof: proofInput }
          : proofInput && typeof proofInput === 'object'
            ? proofInput
            : {}
      const proofBody = {}
      if (typeof proofObj.proof === 'string' && proofObj.proof.trim()) {
        const p = proofObj.proof.trim()
        if (p.startsWith('CRAGR1.')) {
          proofBody.proof_redemption_code = p
        } else if (ORDER_ID_RE.test(p)) {
          proofBody.proof_order_id = p
        } else {
          throw fail('invalid_request', 400)
        }
      }
      if (typeof proofObj.proof_order_id === 'string' && proofObj.proof_order_id.trim()) {
        const oid = proofObj.proof_order_id.trim()
        if (!ORDER_ID_RE.test(oid)) throw fail('invalid_request', 400)
        proofBody.proof_order_id = oid
      }
      if (typeof proofObj.proof_redemption_code === 'string' && proofObj.proof_redemption_code.trim()) {
        const code = proofObj.proof_redemption_code.trim()
        if (!code.startsWith('CRAGR1.')) throw fail('invalid_request', 400)
        proofBody.proof_redemption_code = code
      }
      if (Object.keys(proofBody).length === 0) throw fail('invalid_request', 400)

      return withLock(async () => {
        const authority = await ensurePackageAuthority()
        const hostId = resolveHostId(true)
        if (fromHostId === hostId) throw fail('invalid_request', 400)
        const previous = readLocalEntitlement(authority)
        const rawCred = readOptionalFile(credentialFile, 128)?.trim()
        const existingCred = rawCred && validVoucher(`CRAGR1.${rawCred}`) ? rawCred : null
        const destCred = existingCred ?? resolveCredential(hostId, true)
        const data = await callAuthorityWithRecovery(
          'migrate',
          hostId,
          destCred,
          {
            from_host_id: fromHostId,
            to_host_id: hostId,
            ...proofBody,
          },
          previous,
        )
        let local = previous
        let remote = null
        if (typeof data?.rights?.entitlement === 'string' && data.rights.entitlement.trim()) {
          const trimmedEnt = data.rights.entitlement.trim()
          const nextClaims = verifyCragGeminiHostEntitlement(trimmedEnt, hostId, authority.publicKey, {
            allowExpired: true,
          })
          if (previous && nextClaims.revision < previous.claims.revision) {
            throw fail('gemini_subscription_invalid_entitlement', 502)
          }
          publishFile(entitlementFile, `${trimmedEnt}\n`, 0o644)
          removeFile(syncMarkerFile)
          resetExpiryRefreshBackoff()
          autoBindBackoff.clear()
          local = { hostId, code: trimmedEnt, claims: nextClaims }
          remote = data.rights
        }
        return {
          from_host_id: typeof data.from_host_id === 'string' ? data.from_host_id : fromHostId,
          to_host_id: typeof data.to_host_id === 'string' ? data.to_host_id : hostId,
          migrated_vouchers: Number.isSafeInteger(data.migrated_vouchers) ? data.migrated_vouchers : 0,
          migrated_orders: Number.isSafeInteger(data.migrated_orders) ? data.migrated_orders : 0,
          status: formatStatus({ hostId, authority, local, remote }),
        }
      })
    },

    async rebuildIdentity() {
      return withLock(async () => {
        const nextHostId = rebuildLocalIdentity()
        let authority = null
        try {
          authority = packageAuthority()
        } catch {
          authority = null
        }
        return formatStatus({ hostId: nextHostId, authority, local: null })
      })
    },

    async upgrade() {
      return withLock(async () => {
        const authority = await ensurePackageAuthority()
        const hostId = resolveHostId(false)
        const cred = resolveCredential(hostId, false)
        const previous = readLocalEntitlement(authority)
        if (!previous) throw fail('gemini_subscription_not_active', 409)
        publishFile(syncMarkerFile, 'pending\n', 0o644)
        try {
          const data = await callAuthority('upgrade', hostId, cred, {})
          const claims = verifyCragGeminiHostEntitlement(data.entitlement, hostId, authority.publicKey, {
            allowExpired: true,
          })
          if (claims.version !== 2 || claims.revision < previous.claims.revision) {
            throw fail('gemini_subscription_invalid_entitlement', 502)
          }
          publishFile(entitlementFile, `${data.entitlement}\n`, 0o644)
          removeFile(syncMarkerFile)
          resetExpiryRefreshBackoff()
          autoBindBackoff.clear()
          const upgradedLocal = { hostId, code: data.entitlement, claims }
          const flushed = await flushDeferredReleasesLocked(authority, {
            hostId,
            local: upgradedLocal,
            remote: data,
            cred,
            authoritySynced: true,
            bestEffort: true,
          })
          return formatStatus({
            hostId: flushed.hostId,
            authority,
            local: flushed.local,
            remote: flushed.remote,
          })
        } catch (error) {
          if (error?.code !== 'gemini_subscription_authority_unavailable') removeFile(syncMarkerFile)
          throw error
        }
      })
    },

    async bindEnvironment(envId) {
      return withLock(async () => {
        const env = await callHost('get', { id: envId })
        if (env?.auth_method === 'api_key') throw fail('gemini_subscription_oauth_only', 409)
        const authority = await ensurePackageAuthority()
        const hostId = resolveHostId(false)
        let local = readLocalEntitlement(authority)
        if (!local) throw fail('gemini_subscription_not_active', 409)
        const cred = resolveCredential(hostId, false)
        if (hasDeferredReleases()) {
          const flushed = await flushDeferredReleasesLocked(authority, {
            hostId,
            local,
            cred,
            authoritySynced: false,
            bestEffort: true,
          })
          if (flushed.local) local = flushed.local
        }
        const machineInfo = await callHost('license-machine-code', { id: envId })
        const machineCode = typeof machineInfo?.machine_code === 'string' ? machineInfo.machine_code.trim() : ''
        const identity = parseCragGeminiMachineCode(machineCode)
        if (identity.vm_id !== envId) throw fail('license_binding_mismatch', 409)

        // Hard privacy boundary: binding a Gemini environment uploads its `CRAGM1` machine_code
        // to the external authority. Fail closed BEFORE writing syncMarkerFile or calling HTTP.
        throw fail('machine_code_upload_disabled', 403)
        /* eslint-disable no-unreachable */
        publishFile(syncMarkerFile, 'pending\n', 0o644)
        try {
          const supportsWrapV2 = await probeSupportsWrapV2()
          const bindOptions = supportsWrapV2 ? { extraHeaders: { 'x-crag-wrap': '2' } } : {}
          const request = {
            machine_code: machineCode,
            issuer_public_key_id: authority.issuerId,
            payload_key_id: authority.payloadKeyId,
          }
          let bound
          try {
            bound = await callAuthority('bind', hostId, cred, request, bindOptions)
          } catch (error) {
            if (error?.code !== 'payload_key_conflict' && error?.code !== 'host_binding_conflict') {
              throw error
            }
            bound = await callAuthority('bind', hostId, cred, { ...request, reissue: true }, bindOptions)
          }
          const nextClaims = verifyCragGeminiHostEntitlement(bound.entitlement, hostId, authority.publicKey)
          if (nextClaims.revision < local.claims.revision) {
            throw fail('gemini_subscription_invalid_entitlement', 502)
          }
          const verifiedPermit = verifyCragGeminiSlotPermit(bound.slot_permit, nextClaims, authority.publicKey, {
            expectedHostId: hostId,
            expectedVmId: envId,
            expectedPayloadKeyId: authority.payloadKeyId,
          })
          if (verifiedPermit.permit.seat !== bound.seat) {
            throw fail('gemini_subscription_invalid_entitlement', 502)
          }
          publishFile(entitlementFile, `${bound.entitlement}\n`, 0o644)
          removeFile(syncMarkerFile)
          const activated = await callHost('license-activate', { id: envId, code: bound.slot_permit })
          autoBindBackoff.delete(envId)
          return {
            vm_id: envId,
            seat: bound.seat,
            license: activated,
            subscription: formatStatus({
              hostId,
              authority,
              local: { hostId, code: bound.entitlement, claims: nextClaims },
            }),
          }
        } catch (error) {
          if (error?.code !== 'gemini_subscription_authority_unavailable') removeFile(syncMarkerFile)
          throw error
        }
      })
    },

    async activateEnvironment(envId, code) {
      const trimmed = typeof code === 'string' ? code.trim() : ''
      if (
        !trimmed ||
        (!trimmed.startsWith('CRAGS1.') && !trimmed.startsWith('CRAGL1.') && !trimmed.startsWith('CRAGK1.'))
      ) {
        throw fail('gemini_subscription_invalid_code', 400)
      }
      const env = await callHost('get', { id: envId })
      if (env?.auth_method === 'api_key') throw fail('gemini_subscription_oauth_only', 409)
      const license = await callHost('license-activate', { id: envId, code: trimmed })
      return { vm_id: envId, license }
    },

    async releaseEnvironment(envId, { ignoreMissing = false, deferOnFailure = false } = {}) {
      return withLock(async () => {
        const env = await callHost('get', { id: envId })
        if (env?.auth_method === 'api_key') {
          if (ignoreMissing) return { released: false, seat_required: false }
          throw fail('gemini_subscription_oauth_only', 409)
        }
        const candidate = await callHost('license-release-candidate', { id: envId })
        const permitSha = typeof candidate?.permit_sha256 === 'string' ? candidate.permit_sha256 : null
        if (!permitSha || !HEX64.test(permitSha)) {
          if (ignoreMissing) return { released: false, seat_required: true }
          throw fail('license_required', 409)
        }
        const persistDeferred = () => {
          const deferredHostId = resolveHostId(true)
          saveDeferredRelease(deferredHostId, envId, permitSha)
          deferredFlushBackoffUntil = 0
          return { released: false, reclaim_pending: true, deferred: true }
        }
        let authority
        try {
          authority = packageAuthority()
        } catch (error) {
          if (deferOnFailure && error?.code === 'gemini_subscription_package_unready') {
            return persistDeferred()
          }
          throw error
        }
        const hostId = resolveHostId(false)
        const local = readLocalEntitlement(authority)
        if (!local) {
          if (ignoreMissing) {
            await callHost('license-clear', { id: envId })
            return { released: false, cleared_local: true }
          }
          throw fail('gemini_subscription_not_active', 409)
        }
        if (local.claims.version !== 2) {
          if (ignoreMissing) {
            await callHost('license-clear', { id: envId })
            return { released: false, reclaim_supported: false, cleared_local: true }
          }
          throw fail('gemini_subscription_reclaim_unsupported', 409)
        }
        let cred
        try {
          cred = resolveCredential(hostId, false)
        } catch (error) {
          if (deferOnFailure) return persistDeferred()
          throw error
        }
        const hadSyncMarker = fs.existsSync(syncMarkerFile)
        publishFile(syncMarkerFile, 'pending\n', 0o644)
        let data
        let nextClaims
        try {
          data = await callAuthorityWithRecovery(
            'release',
            hostId,
            cred,
            {
              vm_id: envId,
              permit_sha256: permitSha,
            },
            local,
          )
          nextClaims = verifyCragGeminiHostEntitlement(data.entitlement, hostId, authority.publicKey, {
            allowExpired: true,
          })
          if (
            nextClaims.version !== 2 ||
            nextClaims.revision < local.claims.revision ||
            nextClaims.roster.some((entry) => entry.permit_sha256 === permitSha)
          ) {
            throw fail('gemini_subscription_invalid_entitlement', 502)
          }
          publishFile(entitlementFile, `${data.entitlement.trim()}\n`, 0o644)
          if (!hadSyncMarker) removeFile(syncMarkerFile)
          if (hasDeferredReleases()) {
            try {
              removeDeferredRelease(hostId, envId, permitSha)
            } catch {
              // Best-effort cleanup if this permit was queued earlier.
            }
          }
        } catch (error) {
          if (deferOnFailure) {
            const deferred = persistDeferred()
            if (!hadSyncMarker) removeFile(syncMarkerFile)
            return deferred
          }
          if (error?.code !== 'gemini_subscription_authority_unavailable') removeFile(syncMarkerFile)
          throw error
        }
        await callHost('license-clear', { id: envId })
        autoBindBackoff.clear()
        return {
          released: true,
          vm_id: envId,
          subscription: formatStatus({
            hostId,
            authority,
            local: { hostId, code: data.entitlement.trim(), claims: nextClaims },
            remote: data,
          }),
        }
      })
    },

    async ensureEnvironmentSeat(envId, { env = null, payloadMode = null } = {}) {
      if (busy) return { attempted: false, bound: false, reason: 'busy' }
      const until = autoBindBackoff.get(envId)
      if (until && Date.now() < until) return { attempted: false, bound: false, reason: 'backoff' }
      if (hasDeferredReleases() && Date.now() >= deferredFlushBackoffUntil) {
        await flushDeferredReleases({ bestEffort: true }).catch(() => null)
      }
      if (!canAutoBindLocal()) return { attempted: false, bound: false, reason: 'inactive_or_full' }
      const target = env ?? (await callHost('get', { id: envId }).catch(() => null))
      if (!needsAutoSeatBind(target, { payloadMode })) {
        return { attempted: false, bound: false, reason: 'not_needed' }
      }
      try {
        const result = await this.bindEnvironment(envId)
        return { attempted: true, bound: true, seat: result.seat, result }
      } catch (error) {
        const code = typeof error?.code === 'string' ? error.code : 'bind_failed'
        autoBindBackoff.set(envId, Date.now() + AUTO_BIND_BACKOFF_MS)
        return { attempted: true, bound: false, error_code: code }
      }
    },

    async reconcileEnvironmentSeats(environments, { payloadMode = null } = {}) {
      if (busy) return { boundIds: [] }
      if (hasDeferredReleases() && Date.now() >= deferredFlushBackoffUntil) {
        await flushDeferredReleases({ bestEffort: true }).catch(() => null)
      }
      if (!Array.isArray(environments) || !environments.length) return { boundIds: [] }
      if (!canAutoBindLocal()) return { boundIds: [] }
      const boundIds = []
      for (const env of environments) {
        if (!needsAutoSeatBind(env, { payloadMode })) continue
        const outcome = await this.ensureEnvironmentSeat(env.id, { env, payloadMode })
        if (outcome.bound) {
          boundIds.push(env.id)
          continue
        }
        if (
          outcome.reason === 'inactive_or_full' ||
          outcome.reason === 'busy' ||
          outcome.error_code === 'slot_limit_reached' ||
          outcome.error_code === 'host_subscription_inactive' ||
          outcome.error_code === 'gemini_subscription_authority_unavailable'
        ) {
          break
        }
      }
      return { boundIds }
    },

    async environmentStatus(envId) {
      const env = await callHost('get', { id: envId })
      if (env?.auth_method === 'api_key') {
        return {
          vm_id: envId,
          auth_method: 'api_key',
          seat_required: false,
          license: { product: CRAG_GEMINI_PRODUCT, status: 'not_required', valid: true, vm_id: envId },
        }
      }
      const status = await callHost('license-status', { id: envId })
      return {
        vm_id: envId,
        auth_method: 'oauth',
        seat_required: true,
        ...status,
      }
    },

    checkAdmission(environment, { payloadMode = null } = {}) {
      if (!environment || environment.auth_method === 'api_key') {
        return { ok: true, seat_required: false }
      }
      const lic = environment.crag_license
      if (payloadMode !== 'crag_subscription' && !lic) {
        return { ok: true, seat_required: false }
      }
      if (lic?.valid === true) {
        return { ok: true, seat_required: true, seat: lic.seat ?? null }
      }
      const licCode = typeof lic?.code === 'string' ? lic.code : null
      if (licCode && GEMINI_HOST_RESOURCE_ERROR_CODES.has(licCode)) {
        return {
          ok: false,
          status: 503,
          code: licCode,
          message: GEMINI_HOST_RESOURCE_MESSAGES[licCode],
        }
      }
      if (licCode && GEMINI_SANDBOX_ERROR_CODES.has(licCode)) {
        return {
          ok: false,
          status: 503,
          code: licCode,
          message: GEMINI_SANDBOX_MESSAGES[licCode],
        }
      }
      const code = licCode && Object.hasOwn(GEMINI_LICENSE_MESSAGES, licCode) ? licCode : 'license_required'
      return {
        ok: false,
        status: code === 'gemini_subscription_sync_pending' ? 503 : 403,
        code,
        message: GEMINI_LICENSE_MESSAGES[code],
      }
    },
    async requestArtifactGrant({ arch = 'linux-amd64' } = {}) {
      if (arch !== 'linux-amd64') throw fail('invalid_request', 400)
      const hostId = resolveHostId(false)
      let rawCred = readOptionalFile(credentialFile, 128)?.trim()
      let cred = rawCred && validVoucher(`CRAGR1.${rawCred}`) ? rawCred : null
      const authority = resolveGrantAuthority()
      const safeLocalEntitlement = () => {
        if (!authority) return null
        try {
          return readLocalEntitlement(authority)
        } catch {
          return null
        }
      }
      let local = safeLocalEntitlement()
      const bootstrapPlaceholderIfNeeded = async () => {
        if (!authority) return false
        try {
          const bootstrapped = await callAuthority('status', hostId, null, {})
          if (typeof bootstrapped?.entitlement === 'string' && bootstrapped.entitlement.trim()) {
            const trimmed = bootstrapped.entitlement.trim()
            const nextClaims = verifyCragGeminiHostEntitlement(trimmed, hostId, authority.publicKey, {
              allowExpired: true,
            })
            ensureStorage()
            resolveHostId(true)
            publishFile(entitlementFile, `${trimmed}\n`, 0o644)
            local = { hostId, code: trimmed, claims: nextClaims }
            cred = resolveCredential(hostId, true)
            await callAuthority('recover', hostId, cred, { entitlement: trimmed })
            return true
          }
        } catch {}
        return false
      }
      if (!cred) {
        try {
          await this.status({ sync: true })
        } catch {}
        rawCred = readOptionalFile(credentialFile, 128)?.trim()
        cred = rawCred && validVoucher(`CRAGR1.${rawCred}`) ? rawCred : null
        local = safeLocalEntitlement()
        if (!cred) {
          await bootstrapPlaceholderIfNeeded()
        }
      }
      if (!cred) throw fail('gemini_purchase_required', 403)
      let data
      try {
        data = await callAuthorityWithRecovery('artifact-grant', hostId, cred, { arch }, local)
      } catch (error) {
        if (error?.code === 'auth_forbidden' && !local && (await bootstrapPlaceholderIfNeeded())) {
          try {
            data = await callAuthorityWithRecovery('artifact-grant', hostId, cred, { arch }, local)
          } catch (retryError) {
            if (['not_found', 'host_subscription_inactive', 'auth_forbidden'].includes(retryError?.code)) {
              throw fail('gemini_purchase_required', 403)
            }
            throw retryError
          }
        } else {
          if (['not_found', 'host_subscription_inactive', 'auth_forbidden'].includes(error?.code)) {
            throw fail('gemini_purchase_required', 403)
          }
          throw error
        }
      }
      if (!authority) throw fail('gemini_subscription_package_unready', 409)
      return validateArtifactGrantResponse(data, { product: 'craggemini', hostId, publicKey: authority.publicKey })
    },
  }
}
