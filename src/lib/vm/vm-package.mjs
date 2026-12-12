/**
 * One finished slot as a portable, stateless JSON document (v2; v1 readable for compat).
 * Secrets stay on the returned object; callers must not log the package.
 * Runtime counters, host slot indexes (`vm.id`, `slot_code`), and cluster placement
 * are excluded on v2 export; fingerprint/environment files are preserved verbatim on import.
 */
import crypto from 'node:crypto'
import fs from 'node:fs'
import path from 'node:path'
import { validTimezone } from '../core/timezone.mjs'
import { normalizeAuthScheme } from '../oauth/auth-scheme.mjs'
import {
  persistOauthToVm,
  readWorkerCredentialFile,
  syncSlotClaudeProfileJson,
  writeWorkerCredentialFile,
} from '../oauth/oauth-credentials.mjs'
import {
  ensureVmSlotMachineProfile,
  exportPortableSlotMachineProfile,
  projectProfileToVmFingerprint,
  restoreSlotMachineProfile,
  toPublicSlotMachineProfile,
} from '../identity/slot-machine-profile.mjs'
import { slotHome } from './slot-identity.mjs'
import { oauthToSub2apiExport, resolveCredObject, sub2apiAccountToOauth } from '../oauth/sub2api-account.mjs'
import { normalizeGeminiOAuthImport } from '../gemini/oauth-import.mjs'
import { parseScheduleLevelInput } from '../pool/credential-weight.mjs'
import { applyScheduleOff, applyUnschedulable, migrateScheduleRecord } from '../pool/schedule-state.mjs'
import { parseAllowedModelsPatch } from '../pool/slot-model-gate.mjs'
import { activeHoursOf, parseActiveHoursInput } from '../pool/active-hours.mjs'
import { parseVmQuotaOverride } from '../pool/vm-quota-override.mjs'
import { defaultSeedPolicy, standardSeedPolicy } from '../protocol/seed-policy.mjs'
import {
  applyGeneratedFingerprint,
  MACHINE_ID_RE,
  takenFingerprintKeys,
  writeGuestMachineIdFile,
} from '../identity/workstation-fingerprint.mjs'
import {
  assignComputerFingerprint,
  normalizeFingerprintModes,
  readComputerIdentityJson,
} from '../identity/slot-computer.mjs'
import {
  collectComputerSystemFiles,
  createUnifiedComputerIdentity,
  exportPortableComputerProfile,
  materializeUnifiedComputerIdentity,
  readComputerProfile,
  resolveProxyGeoAndIp,
  syncUnifiedIdentityNetwork,
} from '../identity/unified-identity.mjs'
import { VM_ORIGIN, canBindProxyToVm, normalizeOwnerId } from '../admin/resource-owner.mjs'
import { enrichCodexAccountIdentity, readCodexAccounts, writeCodexAccounts } from './codex-slot.mjs'
import { getCodexKernelMode, upsertSharedCodexAccount } from '../transport/codex-kernel-supervisor.mjs'
import { importCodexAccountCredential } from '../transport/codex-kernel-client.mjs'
import { hasBoundExit, isLocalEgressProxy } from './egress.mjs'
import { isCragDebian13Kernel } from './custom-os-runtime.mjs'
import { normalizeOsKernel } from './os-catalog.mjs'
import { STANDARD_LOCALE, nextNumericIndex, padVm, parseVmIndex } from './vm-runtime.mjs'
import { parseSocks5Fields } from './proxy-pool.mjs'
import { INTERNAL_TARGET_MESSAGE, resolveProxyTarget } from './proxy-target-guard.mjs'
import { seedFreshCliHome } from './vm-recreate.mjs'
import { atomicWriteJson, invalidateVmSlotReadCache, isValidVmId } from './vm-file.mjs'
import { removeVmFromDb } from './vm-db-sync.mjs'
import { bindVmProxy, getVm, listVms } from './vm-registry.mjs'
import { isCodexVm, stampVmKind } from './vm-kind.mjs'
import { isHostCodexSlot, normalizeRuntimeType, RUNTIME_DOCKER, RUNTIME_HOST, runtimeKind } from './runtime-kind.mjs'
import { isLegacyDefaultVmName, parseSlotCode, resolveMigratedVmName } from './slot-code.mjs'
import { normalizeVmConfig, resolveMachineSpec } from './machine-spec.mjs'
import { deriveCredentialKey } from '../stats/credential-lifecycle-tracker.mjs'
import {
  SESSION_SLOT_MAX,
  SESSION_SLOT_MIN,
  normalizeCragKernelVersion,
  normalizeKernelDataplane,
  normalizeSlotPersonaPreset,
  parseCragKernelVersionPatch,
  parseKernelDataplanePatch,
  slotSupportsMachineProfileKernel,
} from './slot-engine.mjs'
export const VM_PACKAGE_TYPE = 'vm2api-vm-package'
export const VM_PACKAGE_VERSION = 2
export const VM_PACKAGE_LEGACY_VERSION = 1

const DEFAULT_KERNEL = 'ubuntu-24.04'
const COMPUTER_FILE_SEGMENT_RE = /^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$/
const SAFE_SYSFILE_BASENAME_RE = /^[A-Za-z0-9._-]+$/
const BASE64_STRICT_RE = /^[A-Za-z0-9+/]*={0,2}$/
const HEX_64_RE = /^[0-9a-f]{64}$/i
const GUEST_MACHINE_ID_RE = MACHINE_ID_RE
const GEMINI_MAX_CONCURRENCY = 64
const AUTO_SLOT_NAME_RE =
  /^(?:(?:gemini:)?(?:g|gemini)-0*\d+|(?:gemini:)?gemini-[0-9a-f]{12,}|vm-(?:[ac]-|codex-)?0*\d+)$/i
const MAC_ADDR_RE = /^([0-9a-f]{2}:){5}[0-9a-f]{2}$/i
const GEMINI_API_KEY_RE = /^AIza[0-9A-Za-z_-]{16,128}$/
const VALID_OS_FAMILIES = new Set(['darwin', 'win32', 'linux'])
const MAX_COMPUTER_FILE_DEPTH = 6
const MAX_COMPUTER_FILE_COUNT = 256
const MAX_COMPUTER_FILE_BYTES = 64 * 1024
const MAX_COMPUTER_FILES_TOTAL_BYTES = 1024 * 1024
const MAX_SYSFILE_ENTRIES = 128
const MAX_SYSFILE_BYTES = 64 * 1024
const STRIP_VM_ID_FILES = new Set(['identity.json', 'pc_identity.json'])
const CLAUDE_PROFILE_ALLOWLIST = [
  'userID',
  'machineID',
  'hasCompletedOnboarding',
  'firstStartTime',
  'installMethod',
  'theme',
  'lastOnboardingVersion',
]
const PROXY_GEO_KEYS = [
  'ip',
  'country',
  'country_code',
  'iso3166',
  'region',
  'region_code',
  'city',
  'timezone',
  'locale',
  'isp',
  'org',
  'asn',
]
const pendingPackageVmIds = new Map()

function reservePackageVmId(vmsDir, id) {
  let ids = pendingPackageVmIds.get(vmsDir)
  if (ids?.has(id)) return null
  if (!ids) pendingPackageVmIds.set(vmsDir, (ids = new Set()))
  ids.add(id)
  let held = true
  return () => {
    if (!held) return
    held = false
    ids.delete(id)
    if (!ids.size && pendingPackageVmIds.get(vmsDir) === ids) pendingPackageVmIds.delete(vmsDir)
  }
}

function isPlainObject(value) {
  return !!value && typeof value === 'object' && !Array.isArray(value)
}

function cloneSafeValue(value, depth = 0) {
  if (depth > 8) return undefined
  if (value === null || typeof value === 'string' || typeof value === 'number' || typeof value === 'boolean') {
    return value
  }
  if (Array.isArray(value)) {
    return value.map((item) => cloneSafeValue(item, depth + 1)).filter((item) => item !== undefined)
  }
  if (typeof value === 'object') {
    const out = {}
    for (const [key, val] of Object.entries(value)) {
      if (key === '__proto__' || key === 'constructor' || key === 'prototype') continue
      const cloned = cloneSafeValue(val, depth + 1)
      if (cloned !== undefined) out[key] = cloned
    }
    return out
  }
  return undefined
}

function isAutoSlotDisplayName(name, id = null, slotCode = null) {
  const trimmed = String(name ?? '').trim()
  if (!trimmed) return true
  if (isLegacyDefaultVmName(trimmed, id)) return true
  if (parseSlotCode(trimmed) !== null) return true
  if (AUTO_SLOT_NAME_RE.test(trimmed)) return true
  if (slotCode && trimmed.toLowerCase() === String(slotCode).trim().toLowerCase()) return true
  return false
}

function portableSlotName(name, id = null, slotCode = null) {
  const trimmed = cleanText(name, 80)
  if (!trimmed || isAutoSlotDisplayName(trimmed, id, slotCode)) return null
  return trimmed
}

function sanitizeProxyGeo(proxy) {
  if (!isPlainObject(proxy)) return null
  const src = isPlainObject(proxy.geo) ? proxy.geo : null
  const flat = {
    ip: proxy.geo_ip,
    country: proxy.geo_country,
    country_code: proxy.geo_country_code,
    iso3166: proxy.geo_country_code,
    region: proxy.geo_region,
    city: proxy.geo_city,
    timezone: proxy.geo_timezone,
    isp: proxy.geo_isp,
    org: proxy.geo_org,
    asn: proxy.geo_asn,
  }
  const out = {}
  for (const key of PROXY_GEO_KEYS) {
    const raw = src && src[key] != null && src[key] !== '' ? src[key] : flat[key]
    if (raw == null || raw === '') continue
    const maxLen = key === 'country_code' || key === 'iso3166' ? 8 : 120
    const cleaned = cleanText(raw, maxLen)
    if (cleaned) out[key] = cleaned
  }
  return Object.keys(out).length ? out : null
}

function cleanIdentityJson(raw) {
  if (!isPlainObject(raw)) return null
  const cloned = cloneSafeValue(raw)
  if (!cloned) return null
  delete cloned.vm_id
  return cloned
}

function stripVmIdFromJsonText(text) {
  try {
    const parsed = JSON.parse(text)
    if (!isPlainObject(parsed) || !Object.hasOwn(parsed, 'vm_id')) return text
    const cleaned = cleanIdentityJson(parsed)
    return `${JSON.stringify(cleaned, null, 2)}\n`
  } catch {
    return text
  }
}

function isSkippedComputerRelPath(relPath, baseName) {
  if (relPath === 'runtime-etc' || relPath.startsWith('runtime-etc/')) return true
  if (relPath === 'system/etc/localtime') return true
  if (/\.tmp(?:\.|$)/i.test(baseName)) return true
  return false
}

function shouldStripVmIdRelPath(relPath) {
  return STRIP_VM_ID_FILES.has(relPath) || STRIP_VM_ID_FILES.has(path.posix.basename(relPath))
}

function encodeComputerFileBuffer(relPath, buf) {
  const text = buf.toString('utf8')
  const isCleanUtf8 = !buf.includes(0) && Buffer.from(text, 'utf8').equals(buf)
  if (isCleanUtf8) {
    return shouldStripVmIdRelPath(relPath) ? stripVmIdFromJsonText(text) : text
  }
  return { encoding: 'base64', data: buf.toString('base64') }
}

/**
 * Collect portable KVM/Docker fingerprint files under `vms/<id>/kvm/fingerprint`.
 * Skips symlinks, `runtime-etc`, `system/etc/localtime`, and temp files; strips `vm_id`.
 */
export function collectSlotComputerFiles(fpDir) {
  if (!fpDir) return null
  let rootSt
  try {
    rootSt = fs.lstatSync(fpDir)
  } catch {
    return null
  }
  if (rootSt.isSymbolicLink() || !rootSt.isDirectory()) return null
  const out = {}
  let count = 0
  let totalBytes = 0

  function walk(dirPath, prefix, depth) {
    if (depth > MAX_COMPUTER_FILE_DEPTH) return
    let entries
    try {
      entries = fs.readdirSync(dirPath).sort()
    } catch {
      return
    }
    for (const name of entries) {
      if (!COMPUTER_FILE_SEGMENT_RE.test(name)) continue
      const rel = prefix ? `${prefix}/${name}` : name
      if (isSkippedComputerRelPath(rel, name)) continue
      const full = path.join(dirPath, name)
      let st
      try {
        st = fs.lstatSync(full)
      } catch {
        continue
      }
      if (st.isSymbolicLink()) continue
      if (st.isDirectory()) {
        walk(full, rel, depth + 1)
        continue
      }
      if (!st.isFile()) continue
      if (st.size > MAX_COMPUTER_FILE_BYTES) continue
      if (count >= MAX_COMPUTER_FILE_COUNT) return
      let buf
      try {
        buf = fs.readFileSync(full)
      } catch {
        continue
      }
      if (buf.length > MAX_COMPUTER_FILE_BYTES) continue
      if (totalBytes + buf.length > MAX_COMPUTER_FILES_TOTAL_BYTES) continue
      out[rel] = encodeComputerFileBuffer(rel, buf)
      count += 1
      totalBytes += buf.length
    }
  }

  walk(fpDir, '', 1)
  return Object.keys(out).length ? out : null
}

function validateAndDecodeComputerFiles(raw) {
  if (raw == null) return { ok: true, value: null }
  if (!isPlainObject(raw)) return fail('invalid_environment', 'environment.computer_files 必须是对象')
  const entries = Object.entries(raw)
  if (entries.length > MAX_COMPUTER_FILE_COUNT) {
    return fail('invalid_environment', `environment.computer_files 文件数超过上限 (${MAX_COMPUTER_FILE_COUNT})`)
  }
  const normalized = {}
  let totalBytes = 0
  for (const [relPath, content] of entries) {
    if (
      typeof relPath !== 'string' ||
      !relPath ||
      relPath.startsWith('/') ||
      relPath.includes('\\') ||
      relPath.includes('\0')
    ) {
      return fail('invalid_environment', `computer_files 路径无效: ${String(relPath).slice(0, 64)}`)
    }
    const parts = relPath.split('/')
    if (parts.length > MAX_COMPUTER_FILE_DEPTH) {
      return fail('invalid_environment', `computer_files 路径层级超过上限: ${relPath.slice(0, 64)}`)
    }
    for (const seg of parts) {
      if (!seg || seg === '.' || seg === '..' || !COMPUTER_FILE_SEGMENT_RE.test(seg)) {
        return fail('invalid_environment', `computer_files 路径段无效: ${relPath.slice(0, 64)}`)
      }
    }
    if (isSkippedComputerRelPath(relPath, parts[parts.length - 1])) {
      return fail('invalid_environment', `computer_files 不允许写入受保护路径: ${relPath}`)
    }
    let decoded
    const stripVmId = shouldStripVmIdRelPath(relPath)
    if (typeof content === 'string') {
      const cleaned = stripVmId ? stripVmIdFromJsonText(content) : content
      decoded = Buffer.from(cleaned, 'utf8')
      if (decoded.length > MAX_COMPUTER_FILE_BYTES) {
        return fail('invalid_environment', `computer_files 文件超过 64 KiB: ${relPath}`)
      }
      normalized[relPath] = cleaned
    } else if (isPlainObject(content) && content.encoding === 'base64' && typeof content.data === 'string') {
      const b64 = content.data
      if (b64.length % 4 !== 0 || !BASE64_STRICT_RE.test(b64)) {
        return fail('invalid_environment', `computer_files base64 格式无效: ${relPath}`)
      }
      decoded = Buffer.from(b64, 'base64')
      if (decoded.toString('base64') !== b64) {
        return fail('invalid_environment', `computer_files base64 校验失败: ${relPath}`)
      }
      if (decoded.length > MAX_COMPUTER_FILE_BYTES) {
        return fail('invalid_environment', `computer_files 文件超过 64 KiB: ${relPath}`)
      }
      if (stripVmId && !decoded.includes(0)) {
        const asText = decoded.toString('utf8')
        const cleaned = stripVmIdFromJsonText(asText)
        if (cleaned !== asText) {
          decoded = Buffer.from(cleaned, 'utf8')
          if (decoded.length > MAX_COMPUTER_FILE_BYTES) {
            return fail('invalid_environment', `computer_files 文件超过 64 KiB: ${relPath}`)
          }
          normalized[relPath] = cleaned
        } else {
          normalized[relPath] = { encoding: 'base64', data: b64 }
        }
      } else {
        normalized[relPath] = { encoding: 'base64', data: b64 }
      }
    } else {
      return fail('invalid_environment', `computer_files 文件内容格式无效: ${relPath}`)
    }
    totalBytes += decoded.length
    if (totalBytes > MAX_COMPUTER_FILES_TOTAL_BYTES) {
      return fail('invalid_environment', 'environment.computer_files 总大小超过 1 MiB')
    }
  }
  return { ok: true, value: Object.keys(normalized).length ? normalized : null }
}

function assertNoSymlinkAt(targetPath) {
  try {
    const st = fs.lstatSync(targetPath)
    if (st.isSymbolicLink()) {
      const err = new Error(`refusing to traverse symlink: ${path.basename(targetPath)}`)
      err.code = 'invalid_environment'
      throw err
    }
    return st
  } catch (err) {
    if (err?.code === 'ENOENT') return null
    throw err
  }
}

/**
 * Restore validated KVM/Docker fingerprint files into `vms/<id>/kvm/fingerprint`.
 * Refuses symlinks at every directory and leaf segment.
 */
export function restoreSlotComputerFiles(fpDir, files) {
  if (!files || !isPlainObject(files) || !Object.keys(files).length) return 0
  const check = validateAndDecodeComputerFiles(files)
  if (!check.ok) {
    const err = new Error(check.error.message)
    err.code = check.error.code
    throw err
  }
  const slotDir = path.dirname(path.dirname(fpDir))
  const kvmDir = path.dirname(fpDir)
  for (const dir of [slotDir, kvmDir, fpDir]) {
    const st = assertNoSymlinkAt(dir)
    if (st && !st.isDirectory()) {
      const err = new Error(`expected directory: ${path.basename(dir)}`)
      err.code = 'invalid_environment'
      throw err
    }
    if (!st) fs.mkdirSync(dir, { recursive: true, mode: 0o755 })
  }
  let written = 0
  for (const [relPath, content] of Object.entries(check.value || {})) {
    const parts = relPath.split('/')
    let cur = fpDir
    for (let i = 0; i < parts.length - 1; i++) {
      cur = path.join(cur, parts[i])
      const st = assertNoSymlinkAt(cur)
      if (st && !st.isDirectory()) {
        const err = new Error(`expected directory: ${parts[i]}`)
        err.code = 'invalid_environment'
        throw err
      }
      if (!st) fs.mkdirSync(cur, { mode: 0o755 })
    }
    const leaf = parts[parts.length - 1]
    const dest = path.join(cur, leaf)
    const leafSt = assertNoSymlinkAt(dest)
    if (leafSt && !leafSt.isFile()) {
      const err = new Error(`expected regular file: ${relPath}`)
      err.code = 'invalid_environment'
      throw err
    }
    const buf = typeof content === 'string' ? Buffer.from(content, 'utf8') : Buffer.from(content.data, 'base64')
    const tmp = path.join(cur, `.${leaf}.${process.pid}.${crypto.randomBytes(4).toString('hex')}.tmp`)
    try {
      fs.writeFileSync(tmp, buf, { mode: 0o644 })
      if (process.platform !== 'win32') fs.chmodSync(tmp, 0o644)
      fs.renameSync(tmp, dest)
    } catch (err) {
      try {
        fs.rmSync(tmp, { force: true })
      } catch {}
      throw err
    }
    written += 1
  }
  if (process.platform !== 'win32') normalizeFingerprintModes(fpDir)
  return written
}

function copyDirNoSymlinks(srcDir, dstDir) {
  const srcSt = assertNoSymlinkAt(srcDir)
  if (!srcSt || !srcSt.isDirectory()) return false
  fs.mkdirSync(dstDir, { recursive: true, mode: 0o755 })
  if (process.platform !== 'win32') fs.chmodSync(dstDir, 0o755)
  for (const name of fs.readdirSync(srcDir)) {
    const srcPath = path.join(srcDir, name)
    const dstPath = path.join(dstDir, name)
    let st
    try {
      st = fs.lstatSync(srcPath)
    } catch {
      continue
    }
    if (st.isSymbolicLink()) continue
    if (st.isDirectory()) {
      copyDirNoSymlinks(srcPath, dstPath)
      if (process.platform !== 'win32') fs.chmodSync(dstPath, st.mode & 0o777)
    } else if (st.isFile()) {
      fs.copyFileSync(srcPath, dstPath)
      if (process.platform !== 'win32') fs.chmodSync(dstPath, st.mode & 0o777)
    }
  }
  if (process.platform !== 'win32') fs.chmodSync(dstDir, srcSt.mode & 0o777)
  return true
}

function replaceSlotComputerFiles(fpDir, files) {
  const slotDir = path.dirname(path.dirname(fpDir))
  const kvmDir = path.dirname(fpDir)
  for (const dir of [slotDir, kvmDir]) {
    const st = assertNoSymlinkAt(dir)
    if (st && !st.isDirectory()) {
      const err = new Error(`expected directory: ${path.basename(dir)}`)
      err.code = 'invalid_environment'
      throw err
    }
    if (!st) fs.mkdirSync(dir, { recursive: true, mode: 0o755 })
  }
  const prevSt = assertNoSymlinkAt(fpDir)
  if (prevSt && !prevSt.isDirectory()) {
    const err = new Error(`expected directory: ${path.basename(fpDir)}`)
    err.code = 'invalid_environment'
    throw err
  }
  const tag = `${process.pid}.${crypto.randomBytes(4).toString('hex')}`
  const stageDir = path.join(kvmDir, `.fingerprint.stage.${tag}`)
  const backupDir = prevSt ? path.join(kvmDir, `.fingerprint.bak.${tag}`) : null
  try {
    const count = restoreSlotComputerFiles(stageDir, files)
    if (count === 0) {
      fs.rmSync(stageDir, { recursive: true, force: true })
      return { count: 0, backupDir: null, existed: Boolean(prevSt), replaced: false }
    }
    if (prevSt) {
      const runtimeEtcSrc = path.join(fpDir, 'runtime-etc')
      try {
        const rtSt = fs.lstatSync(runtimeEtcSrc)
        if (!rtSt.isSymbolicLink() && rtSt.isDirectory()) {
          copyDirNoSymlinks(runtimeEtcSrc, path.join(stageDir, 'runtime-etc'))
        }
      } catch {}
      fs.renameSync(fpDir, backupDir)
    }
    try {
      fs.renameSync(stageDir, fpDir)
    } catch (err) {
      if (backupDir && fs.existsSync(backupDir) && !fs.existsSync(fpDir)) {
        try {
          fs.renameSync(backupDir, fpDir)
        } catch {}
      }
      throw err
    }
    return { count, backupDir, existed: Boolean(prevSt), replaced: true }
  } catch (err) {
    try {
      fs.rmSync(stageDir, { recursive: true, force: true })
    } catch {}
    throw err
  }
}

function snapshotFileEntry(filePath) {
  try {
    const st = fs.lstatSync(filePath)
    if (st.isSymbolicLink()) {
      return { filePath, existed: true, kind: 'symlink', target: fs.readlinkSync(filePath), uid: st.uid, gid: st.gid }
    }
    if (st.isFile()) {
      return {
        filePath,
        existed: true,
        kind: 'file',
        buf: fs.readFileSync(filePath),
        mode: st.mode & 0o777,
        uid: st.uid,
        gid: st.gid,
      }
    }
    return { filePath, existed: true, kind: 'other' }
  } catch (err) {
    if (err?.code === 'ENOENT') return { filePath, existed: false, kind: 'absent' }
    return null
  }
}

function restoreFileEntry(entry) {
  if (!entry || entry.kind === 'other') return
  const isRoot = process.platform !== 'win32' && typeof process.getuid === 'function' && process.getuid() === 0
  try {
    const cur = fs.lstatSync(entry.filePath)
    if (cur.isFile()) {
      try {
        fs.chmodSync(entry.filePath, process.platform === 'win32' ? 0o666 : 0o600)
      } catch {}
    }
  } catch {}
  if (!entry.existed) {
    try {
      fs.rmSync(entry.filePath, { force: true })
    } catch {}
    return
  }
  fs.mkdirSync(path.dirname(entry.filePath), { recursive: true, mode: 0o700 })
  if (entry.kind === 'symlink') {
    try {
      fs.rmSync(entry.filePath, { force: true })
    } catch {}
    fs.symlinkSync(entry.target, entry.filePath)
    if (isRoot && entry.uid != null && entry.gid != null) {
      try {
        fs.lchownSync(entry.filePath, entry.uid, entry.gid)
      } catch {}
    }
    return
  }
  const tmp = `${entry.filePath}.rollback.${process.pid}.${crypto.randomBytes(4).toString('hex')}.tmp`
  try {
    fs.writeFileSync(tmp, entry.buf, { mode: 0o600 })
    fs.renameSync(tmp, entry.filePath)
    if (isRoot && entry.uid != null && entry.gid != null) {
      try {
        fs.chownSync(entry.filePath, entry.uid, entry.gid)
      } catch {}
    }
    if (process.platform !== 'win32' && entry.mode != null) {
      fs.chmodSync(entry.filePath, entry.mode)
    }
  } catch (err) {
    try {
      fs.rmSync(tmp, { force: true })
    } catch {}
    throw err
  }
}

function syncProfileReseedNonce(vm, restoredMp, { clearWhenEmpty = false } = {}) {
  const nonce = typeof restoredMp?.reseed_nonce === 'string' ? restoredMp.reseed_nonce.trim() : ''
  if (nonce) {
    vm.profile_reseed_nonce = nonce
  } else if (clearWhenEmpty) {
    delete vm.profile_reseed_nonce
  }
}

function validateUnifiedSystemFiles(raw) {
  if (raw == null) return { ok: true, value: null }
  if (!isPlainObject(raw)) return fail('invalid_environment', 'environment.system_files 必须是对象')
  const out = {}
  for (const key of ['hostname', 'machine_id', 'timezone', 'locale', 'os_release', 'kin_computer']) {
    if (raw[key] == null) continue
    if (typeof raw[key] !== 'string') {
      return fail('invalid_environment', `system_files.${key} 必须是字符串`)
    }
    if (Buffer.byteLength(raw[key], 'utf8') > MAX_SYSFILE_BYTES) {
      return fail('invalid_environment', `system_files.${key} 超过 64 KiB`)
    }
    out[key] = raw[key]
  }
  for (const mapKey of ['dmi', 'hardware']) {
    if (raw[mapKey] == null) continue
    if (!isPlainObject(raw[mapKey])) {
      return fail('invalid_environment', `system_files.${mapKey} 必须是对象`)
    }
    const entries = Object.entries(raw[mapKey])
    if (entries.length > MAX_SYSFILE_ENTRIES) {
      return fail('invalid_environment', `system_files.${mapKey} 条目超过上限 (${MAX_SYSFILE_ENTRIES})`)
    }
    const mapOut = {}
    for (const [k, v] of entries) {
      if (!SAFE_SYSFILE_BASENAME_RE.test(k) || k === '.' || k === '..') {
        return fail('invalid_environment', `system_files.${mapKey} 键名无效: ${String(k).slice(0, 64)}`)
      }
      if (typeof v !== 'string' && typeof v !== 'number' && typeof v !== 'boolean') {
        return fail('invalid_environment', `system_files.${mapKey}.${k} 值无效`)
      }
      if (Buffer.byteLength(String(v), 'utf8') > MAX_SYSFILE_BYTES) {
        return fail('invalid_environment', `system_files.${mapKey}.${k} 超过 64 KiB`)
      }
      mapOut[k] = String(v)
    }
    out[mapKey] = mapOut
  }
  return { ok: true, value: Object.keys(out).length ? out : null }
}

function sanitizeClaudeProfile(raw) {
  if (!isPlainObject(raw)) return null
  const out = {}
  for (const key of CLAUDE_PROFILE_ALLOWLIST) {
    if (raw[key] === undefined) continue
    const v = raw[key]
    if (typeof v === 'string' || typeof v === 'boolean' || typeof v === 'number') {
      out[key] = typeof v === 'string' ? v.slice(0, 200) : v
    }
  }
  if (isPlainObject(raw.oauthAccount)) {
    const acct = {}
    for (const key of ['accountUuid', 'organizationUuid', 'organizationRole', 'organizationName']) {
      if (typeof raw.oauthAccount[key] === 'string' && raw.oauthAccount[key].trim()) {
        acct[key] = raw.oauthAccount[key].trim().slice(0, 200)
      }
    }
    if (Object.keys(acct).length) out.oauthAccount = acct
  }
  return Object.keys(out).length ? out : null
}

function readSlotClaudeProfileSafe(homeDir) {
  if (!homeDir) return null
  for (const rel of ['.claude.json', path.join('.claude', '.claude.json')]) {
    const file = path.join(homeDir, rel)
    try {
      const st = fs.lstatSync(file)
      if (!st.isFile() || st.isSymbolicLink() || st.size > MAX_COMPUTER_FILE_BYTES) continue
      const parsed = JSON.parse(fs.readFileSync(file, 'utf8'))
      const safe = sanitizeClaudeProfile(parsed)
      if (safe) return safe
    } catch {}
  }
  return null
}

function seedSlotClaudeProfileSafe(
  homeDir,
  profile,
  { replace = false, preserveIdentity = false, includeOauthAccount = true } = {},
) {
  if (!homeDir || !isPlainObject(profile)) return
  const safe = sanitizeClaudeProfile(profile)
  if (!safe) return
  if (!includeOauthAccount) {
    delete safe.oauthAccount
    if (!Object.keys(safe).length) return
  }
  const isRoot = process.platform !== 'win32' && typeof process.getuid === 'function' && process.getuid() === 0
  for (const rel of ['.claude.json', path.join('.claude', '.claude.json')]) {
    const file = path.join(homeDir, rel)
    try {
      const dir = path.dirname(file)
      const dirSt = assertNoSymlinkAt(dir)
      if (!dirSt) fs.mkdirSync(dir, { recursive: true, mode: 0o700 })
      const st = assertNoSymlinkAt(file)
      if (st && !st.isFile()) continue
      let existing = {}
      if (st && !replace) {
        try {
          const parsed = JSON.parse(fs.readFileSync(file, 'utf8'))
          if (isPlainObject(parsed)) existing = parsed
        } catch {}
      }
      const next = { ...existing, ...safe }
      if (preserveIdentity) {
        if (typeof existing.userID === 'string' && existing.userID) next.userID = existing.userID
        if (typeof existing.machineID === 'string' && existing.machineID) next.machineID = existing.machineID
      }
      delete next.email
      delete next.emailAddress
      if (isPlainObject(next.oauthAccount)) {
        delete next.oauthAccount.email
        delete next.oauthAccount.emailAddress
      }
      atomicWriteJson(file, next, { mode: st ? st.mode & 0o777 : 0o600 })
      if (isRoot && st) {
        try {
          fs.chownSync(file, st.uid, st.gid)
        } catch {}
      }
    } catch {}
  }
}

function readGuestMachineIdSafe(projectRoot, id) {
  const file = path.join(projectRoot, 'vms', id, 'machine-id')
  try {
    const st = fs.lstatSync(file)
    if (!st.isFile() || st.isSymbolicLink() || st.size > 128) return null
    const val = fs.readFileSync(file, 'utf8').trim().toLowerCase()
    return GUEST_MACHINE_ID_RE.test(val) ? val : null
  } catch {
    return null
  }
}

function backfillMachineSpec(vm, computerFiles) {
  const base = isPlainObject(vm?.machine) ? cloneSafeValue(vm.machine) : {}
  if (!base.mac) {
    let candidate = null
    if (isPlainObject(computerFiles)) {
      if (typeof computerFiles['hardware.json'] === 'string') {
        try {
          const hw = JSON.parse(computerFiles['hardware.json'])
          candidate = hw?.mac || hw?.mac_address || null
        } catch {}
      }
      if (!candidate && typeof computerFiles['system/hardware/mac'] === 'string') {
        candidate = computerFiles['system/hardware/mac'].trim()
      }
    }
    if (!candidate) candidate = vm?.fingerprint?.hardware?.mac || vm?.machine_profile?.hardware?.mac || null
    if (typeof candidate === 'string' && MAC_ADDR_RE.test(candidate.trim())) {
      base.mac = candidate.trim().toLowerCase()
    }
  }
  return Object.keys(base).length ? base : null
}

function validateMachineProfileObject(mp) {
  if (mp == null) return { ok: true, value: null }
  if (!isPlainObject(mp)) return fail('invalid_environment', 'environment.machine_profile 必须是对象')
  const osFamily = typeof mp.os_family === 'string' ? mp.os_family.trim().toLowerCase() : ''
  if (!VALID_OS_FAMILIES.has(osFamily)) {
    return fail('invalid_environment', 'machine_profile.os_family 必须是 darwin、win32 或 linux')
  }
  const deviceId = typeof mp.device_id === 'string' ? mp.device_id.trim().toLowerCase() : ''
  if (!HEX_64_RE.test(deviceId)) {
    return fail('invalid_environment', 'machine_profile.device_id 必须是 64 位十六进制')
  }
  const machineHome = typeof mp.machine_home === 'string' ? mp.machine_home.trim() : ''
  if (!machineHome || machineHome.length > 260 || /[\x00-\x1f\x7f]/.test(machineHome)) {
    return fail('invalid_environment', 'machine_profile.machine_home 无效')
  }
  for (const seedKey of ['machine_id', 'cwd_seed', 'tool_id_seed', 'session_id_seed']) {
    if (mp[seedKey] != null && mp[seedKey] !== '') {
      if (typeof mp[seedKey] !== 'string' || !HEX_64_RE.test(mp[seedKey].trim())) {
        return fail('invalid_environment', `machine_profile.${seedKey} 必须是 64 位十六进制`)
      }
    }
  }
  if (mp.git_persona != null) {
    if (!isPlainObject(mp.git_persona)) {
      return fail('invalid_environment', 'machine_profile.git_persona 必须是对象')
    }
    const fsSeed = mp.git_persona.feistel_seed
    if (fsSeed != null && fsSeed !== '' && (typeof fsSeed !== 'string' || !HEX_64_RE.test(fsSeed.trim()))) {
      return fail('invalid_environment', 'machine_profile.git_persona.feistel_seed 必须是 64 位十六进制')
    }
  }
  const cloned = cloneSafeValue(mp)
  delete cloned.account_key
  return { ok: true, value: cloned }
}

function parseEnvironment(raw, { platform }) {
  if (raw == null) return { ok: true, value: null }
  if (!isPlainObject(raw)) return fail('invalid_environment', 'environment 必须是对象或 null')
  const out = {}
  if (raw.runtime_type != null && raw.runtime_type !== '') {
    const rt = normalizeRuntimeType(raw.runtime_type, null)
    if (!rt) return fail('invalid_environment', 'environment.runtime_type 无效')
    out.runtime_type = rt
  }
  if (platform === 'gemini') {
    if (raw.computer_profile != null) {
      if (!isPlainObject(raw.computer_profile) || !isPlainObject(raw.computer_profile.device)) {
        return fail('invalid_environment', 'environment.computer_profile 必须包含 device 对象')
      }
      out.computer_profile = exportPortableComputerProfile(raw.computer_profile)
    }
    const sf = validateUnifiedSystemFiles(raw.system_files)
    if (!sf.ok) return sf
    if (sf.value) out.system_files = sf.value
    if (raw.identity_json != null) {
      if (!isPlainObject(raw.identity_json)) {
        return fail('invalid_environment', 'environment.identity_json 必须是对象')
      }
      out.identity_json = cleanIdentityJson(raw.identity_json)
    }
    return { ok: true, value: Object.keys(out).length ? out : null }
  }

  if (raw.fingerprint != null) {
    if (!isPlainObject(raw.fingerprint)) return fail('invalid_environment', 'environment.fingerprint 必须是对象')
    const fp = cloneSafeValue(raw.fingerprint)
    delete fp.vm_id
    out.fingerprint = fp
  }
  if (raw.machine_profile != null) {
    const mp = validateMachineProfileObject(raw.machine_profile)
    if (!mp.ok) return mp
    out.machine_profile = mp.value
  }
  if (raw.machine != null) {
    if (!isPlainObject(raw.machine)) return fail('invalid_environment', 'environment.machine 必须是对象')
    if (raw.machine.mac != null && raw.machine.mac !== '') {
      if (typeof raw.machine.mac !== 'string' || !MAC_ADDR_RE.test(raw.machine.mac.trim())) {
        return fail('invalid_environment', 'environment.machine.mac 格式无效')
      }
    }
    const m = cloneSafeValue(raw.machine)
    if (typeof m.mac === 'string' && m.mac.trim()) m.mac = m.mac.trim().toLowerCase()
    out.machine = m
  }
  if (raw.guest_machine_id != null && raw.guest_machine_id !== '') {
    if (typeof raw.guest_machine_id !== 'string' || !GUEST_MACHINE_ID_RE.test(raw.guest_machine_id.trim())) {
      return fail('invalid_environment', 'environment.guest_machine_id 必须是 32 位十六进制')
    }
    out.guest_machine_id = raw.guest_machine_id.trim().toLowerCase()
  }
  const cf = validateAndDecodeComputerFiles(raw.computer_files)
  if (!cf.ok) return cf
  if (cf.value) out.computer_files = cf.value
  if (raw.claude_profile != null) {
    if (!isPlainObject(raw.claude_profile)) return fail('invalid_environment', 'environment.claude_profile 必须是对象')
    const safeProfile = sanitizeClaudeProfile(raw.claude_profile)
    if (safeProfile) out.claude_profile = safeProfile
  }
  if (raw.computer_profile != null) {
    if (!isPlainObject(raw.computer_profile) || !isPlainObject(raw.computer_profile.device)) {
      return fail('invalid_environment', 'environment.computer_profile 必须包含 device 对象')
    }
    out.computer_profile = exportPortableComputerProfile(raw.computer_profile)
  }
  const sf = validateUnifiedSystemFiles(raw.system_files)
  if (!sf.ok) return sf
  if (sf.value) out.system_files = sf.value
  if (raw.identity_json != null) {
    if (!isPlainObject(raw.identity_json)) return fail('invalid_environment', 'environment.identity_json 必须是对象')
    out.identity_json = cleanIdentityJson(raw.identity_json)
  }
  return { ok: true, value: Object.keys(out).length ? out : null }
}

/**
 * Unwrap either a bare `vm2api-vm-package` JSON document or an envelope
 * `{ package: <doc>, proxy_id?, auto_allocate_proxy?, stateless?, start?, ... }`.
 */
export function unwrapPackageEnvelope(raw) {
  if (!isPlainObject(raw)) return { doc: raw, options: {} }
  if (isPlainObject(raw.package)) {
    const { package: pkg, ...rest } = raw
    return { doc: pkg, options: rest }
  }
  return { doc: raw, options: {} }
}

function classifyPackagePlatform(raw) {
  const value = cleanText(raw, 24).toLowerCase()
  if (!value) return null
  if (value === 'gemini') return 'gemini'
  if (value === 'openai' || value === 'codex' || value === 'gpt' || value === 'chatgpt') return 'openai'
  if (value === 'anthropic' || value === 'claude') return 'anthropic'
  return `unknown:${value}`
}

function resolvePackagePlatform(doc) {
  const vm = isPlainObject(doc?.vm) ? doc.vm : null
  const vmPlatform = classifyPackagePlatform(vm?.platform)
  const vmFamily = classifyPackagePlatform(vm?.family)
  if (vmPlatform && vmFamily && vmPlatform !== vmFamily) {
    return fail('credential_kind_mismatch', 'vm.platform 与 vm.family 冲突')
  }
  const explicit = vmPlatform || vmFamily
  if (explicit === 'gemini' || explicit === 'openai' || explicit === 'anthropic') {
    return { ok: true, platform: explicit }
  }
  if (explicit) return { ok: true, platform: 'anthropic' }
  const credPlatform = classifyPackagePlatform(doc?.credential?.platform)
  if (credPlatform === 'gemini' || credPlatform === 'openai') {
    return { ok: true, platform: credPlatform }
  }
  return { ok: true, platform: 'anthropic' }
}

/** Return true when `raw` (bare package or `{ package }` envelope) targets Gemini. */
export function isGeminiPackageDoc(raw) {
  const { doc } = unwrapPackageEnvelope(raw)
  if (!isPlainObject(doc) || doc.type !== VM_PACKAGE_TYPE || !isPlainObject(doc.vm)) return false
  const resolved = resolvePackagePlatform(doc)
  return resolved.ok && resolved.platform === 'gemini'
}

function fail(code, message) {
  return { ok: false, error: { code, message } }
}

function has(obj, key) {
  return !!obj && Object.prototype.hasOwnProperty.call(obj, key)
}

function cleanText(value, max) {
  return String(value ?? '')
    .trim()
    .slice(0, max)
}

function integer(value, min, max) {
  return typeof value === 'number' && Number.isInteger(value) && value >= min && value <= max
}

function operatorSchedulable(vm) {
  return !(vm?.schedule_manual === true && vm?.schedulable === false)
}

function engineOf(value) {
  if (value == null || value === '') return ''
  const raw = String(value).trim().toLowerCase()
  if (raw === 'inherit' || raw === 'global' || raw === 'default' || raw === 'auto') return ''
  if (raw === 'rust' || raw === 'kernel' || raw === 'kin-kernel') return 'rust'
  if (raw === 'go' || raw === 'worker' || raw === 'go-worker') return 'go'
  return null
}

function personaOf(value) {
  if (value == null || value === '') return ''
  const raw = String(value).trim().toLowerCase()
  if (raw === 'inherit' || raw === 'global' || raw === 'default') return ''
  const parsed = normalizeSlotPersonaPreset(value, { inherit: false })
  return parsed || null
}

function policyFromVm(vm, codex) {
  const policy = vm?.policy && typeof vm.policy === 'object' ? vm.policy : {}
  const out = {
    weight: integer(policy.weight, 1, 100) ? policy.weight : 10,
  }
  if (integer(policy.maxConcurrency, codex ? 1 : 0, 256)) {
    out.maxConcurrency = policy.maxConcurrency
    out.concurrencyOverride = policy.concurrencyOverride === true
  }
  if (integer(policy.maxRpm, 0, 1_000_000)) {
    out.maxRpm = policy.maxRpm
    out.rpmOverride = policy.rpmOverride === true
  }
  if (codex && integer(policy.maxSessions, 0, 256)) {
    out.maxSessions = policy.maxSessions
    out.sessionsOverride = policy.sessionsOverride === true
  }
  if (!codex && integer(policy.sessionSlots, SESSION_SLOT_MIN, SESSION_SLOT_MAX)) {
    out.sessionSlots = policy.sessionSlots
    out.sessionSlotsOverride = policy.sessionSlotsOverride === true
  }
  if (!codex) {
    if (policy.maxPrimarySessionsOverride === true && integer(policy.maxPrimarySessions, 1, SESSION_SLOT_MAX)) {
      out.maxPrimarySessions = policy.maxPrimarySessions
      out.maxPrimarySessionsOverride = true
    } else {
      out.maxPrimarySessions = null
      out.maxPrimarySessionsOverride = false
    }
    if (policy.maxSubagentsPerSessionOverride === true && integer(policy.maxSubagentsPerSession, 0, SESSION_SLOT_MAX)) {
      out.maxSubagentsPerSession = policy.maxSubagentsPerSession
      out.maxSubagentsPerSessionOverride = true
    } else {
      out.maxSubagentsPerSession = null
      out.maxSubagentsPerSessionOverride = false
    }
  }
  if (policy.priority != null) out.priority = policy.priority
  if (policy.quota && typeof policy.quota === 'object') out.quota = policy.quota
  if (Array.isArray(policy.allowed_models)) out.allowed_models = policy.allowed_models
  // Explicit null: writing the package back restores a 24h slot instead of keeping a later window.
  out.active_hours = activeHoursOf({ policy })
  return out
}

export function proxyDocument(proxy, label) {
  if (!proxy || typeof proxy !== 'object') return null
  if (isLocalEgressProxy(proxy)) return { kind: 'local' }
  const host = cleanText(proxy.host, 253)
  const port = Number(proxy.port)
  if (!host || !Number.isInteger(port)) return null
  const rawScheme = cleanText(proxy.scheme || proxy.kind || proxy.protocol, 16).toLowerCase()
  const kind = rawScheme === 'http' ? 'http' : 'socks5'
  const username = proxy.username == null || proxy.username === '' ? null : String(proxy.username)
  const password = username == null || proxy.password == null ? null : String(proxy.password)
  const out = {
    kind,
    host,
    port,
    username,
    password,
    label: cleanText(label || proxy.label, 80) || null,
  }
  if (typeof proxy.domain_forward === 'boolean') out.domain_forward = proxy.domain_forward
  if (typeof proxy.dns_disable_svcb_https === 'boolean') out.dns_disable_svcb_https = proxy.dns_disable_svcb_https
  const geo = sanitizeProxyGeo(proxy)
  if (geo) out.geo = geo
  return out
}

function codexAccount(row) {
  if (!row || typeof row !== 'object') return null
  const access = String(row.access_token || '').trim()
  const refresh = String(row.refresh_token || '').trim()
  if (!access && !refresh) return null
  const out = {
    id: cleanText(row.id || row.email || row.chatgpt_account_id || 'codex', 120) || 'codex',
    access_token: access,
    refresh_token: refresh,
    id_token: String(row.id_token || ''),
    expires_at: Number(row.expires_at) || 0,
    chatgpt_account_id: cleanText(row.chatgpt_account_id, 80),
    email: cleanText(row.email, 120) || null,
  }
  if (row.account_id) out.account_id = cleanText(row.account_id, 120)
  if (row.chatgpt_plan_type) out.chatgpt_plan_type = cleanText(row.chatgpt_plan_type, 64)
  if (row.chatgpt_subscription_active_until) {
    out.chatgpt_subscription_active_until = cleanText(row.chatgpt_subscription_active_until, 64)
  }
  return out
}

function buildAnthropicAccountMeta(vm = {}, claudeCred = null) {
  const c = isPlainObject(vm?.claude) ? vm.claude : {}
  const cred = isPlainObject(claudeCred) ? resolveCredObject(claudeCred) : {}
  const out = {}
  const email = cleanText(cred.email || cred.email_address || cred.emailAddress || c.email || vm.email, 200)
  if (email) out.email = email
  const accountUuid = cleanText(cred.account_uuid || cred.accountUuid || c.account_uuid || vm.account_uuid, 120)
  if (accountUuid) out.account_uuid = accountUuid
  const orgUuid = cleanText(cred.org_uuid || cred.orgUuid || c.org_uuid || vm.org_uuid, 120)
  if (orgUuid) out.org_uuid = orgUuid
  const mode = cleanText(cred.mode || cred.type || c.mode, 32)
  if (mode) out.mode = mode
  const authScheme = normalizeAuthScheme(cred.auth_scheme || cred.authScheme || c.auth_scheme || vm.auth_scheme)
  if (authScheme) out.auth_scheme = authScheme
  const subType = cleanText(cred.subscription_type || cred.subscriptionType || c.subscription_type, 64)
  if (subType) out.subscription_type = subType
  const rlTier = cleanText(cred.rate_limit_tier || cred.rateLimitTier || c.rate_limit_tier, 80)
  if (rlTier) out.rate_limit_tier = rlTier
  const acctTier = cleanText(cred.account_tier || c.account_tier, 32)
  if (acctTier) out.account_tier = acctTier
  const acctTierSource = cleanText(cred.account_tier_source || c.account_tier_source, 32)
  if (acctTierSource) out.account_tier_source = acctTierSource
  const oauthReg = cleanText(cred.oauth_registration || c.oauth_registration, 32).toLowerCase()
  if (oauthReg === 'console' || oauthReg === 'oauth') out.oauth_registration = oauthReg
  const subProfile = isPlainObject(cred.subscription_profile)
    ? cloneSafeValue(cred.subscription_profile)
    : isPlainObject(c.subscription_profile)
      ? cloneSafeValue(c.subscription_profile)
      : null
  if (subProfile) out.subscription_profile = subProfile
  const subExpiresAt = cred.subscription_expires_at ?? c.subscription_expires_at ?? vm.subscription_expires_at
  if (subExpiresAt != null && subExpiresAt !== '') out.subscription_expires_at = subExpiresAt
  const baseUrl = cleanText(cred.base_url || cred.baseUrl || c.base_url, 240)
  if (mode === 'apikey' && baseUrl) out.base_url = baseUrl
  return Object.keys(out).length ? out : null
}

function buildCodexAccountMeta(vm = {}, accounts = []) {
  const c = isPlainObject(vm?.codex) ? vm.codex : {}
  const primary = Array.isArray(accounts) && accounts[0] ? accounts[0] : {}
  const out = {}
  const email = cleanText(primary.email || c.email || vm.email, 200)
  if (email) out.email = email
  const chatgptAccountId = cleanText(primary.chatgpt_account_id || c.chatgpt_account_id, 120)
  if (chatgptAccountId) out.chatgpt_account_id = chatgptAccountId
  const planType = cleanText(primary.chatgpt_plan_type || c.chatgpt_plan_type, 64)
  if (planType) out.chatgpt_plan_type = planType
  const subUntil = cleanText(primary.chatgpt_subscription_active_until || c.chatgpt_subscription_active_until, 64)
  if (subUntil) out.chatgpt_subscription_active_until = subUntil
  const subExpiresAt = c.subscription_expires_at ?? vm.subscription_expires_at
  if (subExpiresAt != null && subExpiresAt !== '') out.subscription_expires_at = subExpiresAt
  return Object.keys(out).length ? out : null
}

export function buildVmPackage({
  vm,
  proxy = null,
  proxyLabel = null,
  claudeCred = null,
  codexAccounts = [],
  account = null,
  environment = null,
  stateless = false,
  version = null,
  now = new Date(),
} = {}) {
  const codex = isCodexVm(vm)
  const kind = stampVmKind({}, vm)
  const runtimeType = runtimeKind(vm)
  const hostCodex = codex && runtimeType === RUNTIME_HOST
  const isStateless = stateless === true || version === VM_PACKAGE_VERSION || !vm?.id
  const docVersion = isStateless ? VM_PACKAGE_VERSION : VM_PACKAGE_LEGACY_VERSION
  const customName = isStateless ? portableSlotName(vm?.name, vm?.id, vm?.slot_code) : vm?.name || vm?.id || ''
  const vmSection = {
    ...(isStateless ? {} : { id: vm.id }),
    name: isStateless ? customName : customName || vm.id,
    platform: kind.platform,
    family: kind.family,
    runtime_type: runtimeType,
    kernel: hostCodex ? normalizeOsKernel(vm.kernel) || null : normalizeOsKernel(vm.kernel) || DEFAULT_KERNEL,
    timezone: vm.timezone || null,
    timezone_source: vm.timezone_source || 'auto',
    locale: vm.locale || STANDARD_LOCALE,
    region: vm.region || null,
    note: vm.note || '',
    persona_preset: personaOf(vm.persona_preset) || '',
    inference_engine: engineOf(vm.inference_engine) || '',
    dataplane: normalizeKernelDataplane(vm.dataplane, { inherit: true }) || '',
    crag_kernel_version: normalizeCragKernelVersion(vm.crag_kernel_version, { inherit: true }) || '',
    auth_scheme: codex ? '' : normalizeAuthScheme(vm.claude?.auth_scheme || vm.auth_scheme),
    proxy_cli_enabled: hasBoundExit(proxy || vm.proxy),
    schedulable: operatorSchedulable(vm),
    schedule_manual: vm.schedule_manual === true,
    policy: policyFromVm(vm, codex),
    seed_policy: defaultSeedPolicy(vm.seed_policy || {}),
  }
  const normalizedCodexAccounts = codex
    ? (Array.isArray(codexAccounts) ? codexAccounts : []).map(codexAccount).filter(Boolean)
    : []
  const accountMeta =
    isPlainObject(account) && Object.keys(account).length
      ? cloneSafeValue(account)
      : codex
        ? buildCodexAccountMeta(vm, normalizedCodexAccounts)
        : buildAnthropicAccountMeta(vm, claudeCred)
  const doc = {
    type: VM_PACKAGE_TYPE,
    version: docVersion,
    ...(isStateless ? { stateless: true } : {}),
    exported_at: now.toISOString(),
    vm: vmSection,
    ...(accountMeta ? { account: accountMeta } : isStateless ? { account: null } : {}),
    proxy: proxyDocument(proxy, proxyLabel),
    ...(environment ? { environment: cloneSafeValue(environment) } : isStateless ? { environment: null } : {}),
    credential: null,
  }
  const resolvedClaudeCred = !codex && isPlainObject(claudeCred) ? resolveCredObject(claudeCred) : null
  const hasClaudeSecret = Boolean(
    resolvedClaudeCred &&
      (resolvedClaudeCred.access_token ||
        resolvedClaudeCred.accessToken ||
        resolvedClaudeCred.refresh_token ||
        resolvedClaudeCred.refreshToken ||
        resolvedClaudeCred.api_key ||
        resolvedClaudeCred.apiKey),
  )
  if (codex) {
    if (normalizedCodexAccounts.length) doc.credential = { platform: 'openai', accounts: normalizedCodexAccounts }
  } else if (hasClaudeSecret) {
    doc.credential = {
      platform: 'anthropic',
      export: oauthToSub2apiExport(vm, claudeCred, {
        now,
        ...(isStateless ? { accountName: customName || accountMeta?.email || 'claude-oauth' } : {}),
      }),
    }
  }
  return doc
}

/** Build a stateless v2 portable package for a Gemini environment. */
export function buildGeminiPackage({
  env = {},
  prefs = {},
  proxy = null,
  proxyLabel = null,
  credential = null,
  credentialFormat = null,
  apiKey = null,
  computerProfile = null,
  systemFiles = null,
  identityJson = null,
  now = new Date(),
} = {}) {
  const method = env?.auth_method === 'api_key' || apiKey ? 'api_key' : 'oauth'
  const rawName = prefs?.display_name || env?.name || ''
  const customName = portableSlotName(rawName, env?.id, env?.slot_code)
  const envAcc = isPlainObject(env?.account) ? env.account : {}
  const profileAcc = isPlainObject(computerProfile?.account) ? computerProfile.account : {}
  const credObj = isPlainObject(credential) ? credential : {}
  const email = cleanText(credObj.email || envAcc.email || profileAcc.principal_email, 200) || null
  const principalEmail = cleanText(credObj.principal_email || profileAcc.principal_email || email, 200) || null
  const projectId = cleanText(credObj.project_id || envAcc.project_id, 128) || null
  const oauthClientId = cleanText(credObj.oauth_client_id || profileAcc.oauth_client_id, 240) || null
  const tosAccepted =
    typeof credObj.tos_accepted === 'boolean'
      ? credObj.tos_accepted
      : typeof profileAcc.tos_accepted === 'boolean'
        ? profileAcc.tos_accepted
        : null
  const isGcpTos =
    typeof credObj.is_gcp_tos === 'boolean'
      ? credObj.is_gcp_tos
      : typeof profileAcc.is_gcp_tos === 'boolean'
        ? profileAcc.is_gcp_tos
        : null
  const account = {}
  if (email) account.email = email
  if (principalEmail) account.principal_email = principalEmail
  if (projectId) account.project_id = projectId
  if (oauthClientId) account.oauth_client_id = oauthClientId
  if (tosAccepted !== null) account.tos_accepted = tosAccepted
  if (isGcpTos !== null) account.is_gcp_tos = isGcpTos
  if (envAcc.tier) account.tier = cleanText(envAcc.tier, 64)
  if (env?.auth_state) account.auth_state = cleanText(env.auth_state, 32)
  if (prefs?.subscription_expires_at != null && prefs.subscription_expires_at !== '') {
    account.subscription_expires_at = prefs.subscription_expires_at
  }

  const maxConcurrency = Number(env?.max_concurrency)
  const weight = Number(prefs?.weight)
  const scheduleLevel = Number(prefs?.schedule_level)
  const policy = {}
  if (Number.isInteger(weight) && weight >= 1 && weight <= 100) policy.weight = weight
  if (Number.isInteger(scheduleLevel) && scheduleLevel >= 1 && scheduleLevel <= 10) {
    policy.schedule_level = scheduleLevel
  }

  const portableProfile = exportPortableComputerProfile(computerProfile)
  const cleanId = cleanIdentityJson(identityJson)
  const cleanSysFiles = isPlainObject(systemFiles) ? cloneSafeValue(systemFiles) : null
  const environment =
    portableProfile || cleanSysFiles || cleanId
      ? {
          runtime_type: RUNTIME_HOST,
          ...(portableProfile ? { computer_profile: portableProfile } : {}),
          ...(cleanSysFiles ? { system_files: cleanSysFiles } : {}),
          ...(cleanId ? { identity_json: cleanId } : {}),
        }
      : null

  let credBlock = null
  const cleanApiKey = typeof apiKey === 'string' ? apiKey.trim() : ''
  if (method === 'api_key' && cleanApiKey) {
    credBlock = {
      platform: 'gemini',
      auth_method: 'api_key',
      api_key: cleanApiKey,
    }
  } else if (method === 'oauth' && isPlainObject(credential) && Object.keys(credential).length) {
    credBlock = {
      platform: 'gemini',
      auth_method: 'oauth',
      ...(credentialFormat ? { format: cleanText(credentialFormat, 48) } : {}),
      data: cloneSafeValue(credential),
    }
  }

  return {
    type: VM_PACKAGE_TYPE,
    version: VM_PACKAGE_VERSION,
    stateless: true,
    exported_at: now.toISOString(),
    vm: {
      name: customName,
      platform: 'gemini',
      family: 'gemini',
      runtime_type: RUNTIME_HOST,
      auth_method: method,
      ...(Number.isInteger(maxConcurrency) && maxConcurrency >= 1 && maxConcurrency <= GEMINI_MAX_CONCURRENCY
        ? { max_concurrency: maxConcurrency }
        : {}),
      schedulable: prefs?.schedulable !== false,
      telemetry_enabled: typeof prefs?.telemetry_enabled === 'boolean' ? prefs.telemetry_enabled : null,
      policy,
      ...(Array.isArray(env?.call_models) && env.call_models.length
        ? { call_models: env.call_models.filter((m) => typeof m === 'string' && m.trim()).slice(0, 64) }
        : {}),
    },
    account: Object.keys(account).length ? account : null,
    proxy: proxyDocument(proxy, proxyLabel),
    environment,
    credential: credBlock,
  }
}

function parsePolicy(raw, codex) {
  if (raw == null) return { ok: true, value: {} }
  if (typeof raw !== 'object' || Array.isArray(raw)) return fail('invalid_package', 'vm.policy 必须是对象')
  const value = {}
  if (has(raw, 'maxConcurrency')) {
    if (!integer(raw.maxConcurrency, codex ? 1 : 0, 256)) {
      return fail('invalid_package', 'maxConcurrency 超出范围')
    }
    value.maxConcurrency = raw.maxConcurrency
    value.concurrencyOverride = raw.concurrencyOverride !== false
  } else if (has(raw, 'concurrencyOverride')) {
    if (typeof raw.concurrencyOverride !== 'boolean') return fail('invalid_package', 'concurrencyOverride 必须是布尔')
    value.concurrencyOverride = raw.concurrencyOverride
  }
  if (has(raw, 'maxRpm')) {
    if (!integer(raw.maxRpm, 0, 1_000_000)) return fail('invalid_package', 'maxRpm 超出范围')
    value.maxRpm = raw.maxRpm
    value.rpmOverride = raw.rpmOverride !== false
  } else if (has(raw, 'rpmOverride')) {
    if (typeof raw.rpmOverride !== 'boolean') return fail('invalid_package', 'rpmOverride 必须是布尔')
    value.rpmOverride = raw.rpmOverride
  }
  if (codex && has(raw, 'maxSessions')) {
    if (!integer(raw.maxSessions, 0, 256)) return fail('invalid_package', 'maxSessions 超出范围')
    value.maxSessions = raw.maxSessions
    value.sessionsOverride = raw.sessionsOverride !== false
  }
  if (!codex && has(raw, 'sessionSlots')) {
    if (raw.sessionSlots == null) {
      value.sessionSlots = null
      value.sessionSlotsOverride = false
    } else if (!integer(raw.sessionSlots, SESSION_SLOT_MIN, SESSION_SLOT_MAX)) {
      return fail('invalid_package', 'sessionSlots 超出范围')
    } else {
      value.sessionSlots = raw.sessionSlots
      value.sessionSlotsOverride = raw.sessionSlotsOverride !== false
    }
  }
  if (!codex && has(raw, 'maxPrimarySessions')) {
    if (raw.maxPrimarySessions == null) {
      value.maxPrimarySessions = null
      value.maxPrimarySessionsOverride = false
    } else if (!integer(raw.maxPrimarySessions, 1, SESSION_SLOT_MAX)) {
      return fail('invalid_package', 'maxPrimarySessions 超出范围')
    } else {
      value.maxPrimarySessions = raw.maxPrimarySessions
      value.maxPrimarySessionsOverride = raw.maxPrimarySessionsOverride !== false
    }
  }
  if (!codex && has(raw, 'maxSubagentsPerSession')) {
    if (raw.maxSubagentsPerSession == null) {
      value.maxSubagentsPerSession = null
      value.maxSubagentsPerSessionOverride = false
    } else if (!integer(raw.maxSubagentsPerSession, 0, SESSION_SLOT_MAX)) {
      return fail('invalid_package', 'maxSubagentsPerSession 超出范围')
    } else {
      value.maxSubagentsPerSession = raw.maxSubagentsPerSession
      value.maxSubagentsPerSessionOverride = raw.maxSubagentsPerSessionOverride !== false
    }
  }
  if (has(raw, 'weight')) {
    if (!integer(raw.weight, 1, 100)) return fail('invalid_package', 'weight 必须是 1 到 100 的整数')
    value.weight = raw.weight
  }
  if (has(raw, 'priority')) {
    const parsed = parseScheduleLevelInput(raw.priority)
    if (!parsed.ok) return fail('invalid_package', parsed.error || '调度等级无效')
    value.priority = parsed.value
  }
  if (has(raw, 'quota')) {
    const parsed = parseVmQuotaOverride(raw.quota)
    if (!parsed.ok) return fail('invalid_package', parsed.error || '配额覆盖无效')
    value.quota = parsed.value
  }
  if (has(raw, 'allowed_models')) {
    const parsed = parseAllowedModelsPatch(raw.allowed_models, { platform: codex ? 'openai' : 'anthropic' })
    if (!parsed.ok) return fail('invalid_package', parsed.error || '允许模型无效')
    value.allowed_models = parsed.value
  }
  if (has(raw, 'active_hours')) {
    const parsed = parseActiveHoursInput(raw.active_hours)
    if (!parsed.ok) return fail('invalid_package', parsed.error || '工作时段配置无效')
    value.active_hours = parsed.value
  }
  return { ok: true, value }
}

export function parseProxy(raw) {
  if (raw == null) return { ok: true, value: null }
  if (typeof raw !== 'object' || Array.isArray(raw)) return fail('invalid_package', 'proxy 必须是对象或 null')
  const rawKind = cleanText(raw.kind || raw.scheme || raw.protocol, 16).toLowerCase()
  if (rawKind === 'local' || raw.host === 'local') return { ok: true, value: { kind: 'local' } }
  if (rawKind && rawKind !== 'socks5' && rawKind !== 'socks5h' && rawKind !== 'http') {
    return fail('invalid_proxy', '代理协议仅支持 socks5、http 或 local')
  }
  const scheme = rawKind === 'http' ? 'http' : 'socks5'
  if (raw.password && !cleanText(raw.username ?? raw.user, 200)) {
    return fail('invalid_proxy', `${scheme.toUpperCase()} 不能只有密码没有用户名`)
  }
  const parsed = parseSocks5Fields({
    scheme,
    host: raw.host,
    port: raw.port,
    username: raw.username ?? raw.user,
    password: raw.password ?? raw.pass,
  })
  if (!parsed) return fail('invalid_proxy', `${scheme.toUpperCase()} 地址无效`)
  if (has(raw, 'domain_forward') && raw.domain_forward != null && typeof raw.domain_forward !== 'boolean') {
    return fail('invalid_proxy', 'proxy.domain_forward 必须是布尔值')
  }
  if (
    has(raw, 'dns_disable_svcb_https') &&
    raw.dns_disable_svcb_https != null &&
    typeof raw.dns_disable_svcb_https !== 'boolean'
  ) {
    return fail('invalid_proxy', 'proxy.dns_disable_svcb_https 必须是布尔值')
  }
  const out = {
    kind: parsed.scheme,
    scheme: parsed.scheme,
    host: parsed.host,
    port: parsed.port,
    username: parsed.username,
    password: parsed.password,
    label: cleanText(raw.label, 80) || null,
  }
  if (typeof raw.domain_forward === 'boolean') out.domain_forward = raw.domain_forward
  if (typeof raw.dns_disable_svcb_https === 'boolean') out.dns_disable_svcb_https = raw.dns_disable_svcb_https
  const geo = sanitizeProxyGeo(raw)
  if (geo) out.geo = geo
  return { ok: true, value: out }
}

function parseCredential(raw, codex, accountMeta = null) {
  if (raw == null) return { ok: true, value: null }
  if (typeof raw !== 'object' || Array.isArray(raw)) return fail('invalid_package', 'credential 必须是对象或 null')
  const platformKind = classifyPackagePlatform(raw.platform)
  if (platformKind === 'gemini') {
    return fail('credential_kind_mismatch', '不能把 Gemini 凭证放入 Claude/Codex 包')
  }
  if (codex || platformKind === 'openai') {
    if (!codex) return fail('credential_kind_mismatch', 'Claude 槽的包不能带 Codex 凭证')
    if (platformKind && platformKind !== 'openai') {
      return fail('credential_kind_mismatch', 'Codex 槽的包不能带 Claude 凭证')
    }
    const rows = Array.isArray(raw.accounts) ? raw.accounts : []
    const accounts = rows.map(codexAccount).filter(Boolean)
    if (!accounts.length) return fail('credential_required', 'Codex 包需要 access_token 或 refresh_token')
    return { ok: true, value: { platform: 'openai', accounts } }
  }
  if (platformKind && platformKind !== 'anthropic') {
    return fail('credential_kind_mismatch', '凭证平台与槽位不匹配')
  }
  const exportDoc = raw.export && typeof raw.export === 'object' ? raw.export : raw
  let oauth
  try {
    oauth = sub2apiAccountToOauth(
      isPlainObject(accountMeta)
        ? { type: VM_PACKAGE_TYPE, account: accountMeta, credential: { platform: 'anthropic', export: exportDoc } }
        : exportDoc,
    )
  } catch {
    oauth = null
  }
  if (!oauth?.access_token && !oauth?.refresh_token && !oauth?.api_key) {
    return fail('credential_required', 'Claude 包需要 access_token、refresh_token 或 api_key')
  }
  return { ok: true, value: { platform: 'anthropic', export: exportDoc, oauth } }
}

function parseGeminiCredential(raw, expectedMethod, accountMeta = null) {
  if (raw == null) return { ok: true, value: null }
  if (!isPlainObject(raw)) return fail('invalid_package', 'credential 必须是对象或 null')
  const platform = cleanText(raw.platform, 16).toLowerCase()
  if (platform && platform !== 'gemini') {
    return fail('credential_kind_mismatch', 'Gemini 包不能携带其他平台凭证')
  }
  const method = cleanText(raw.auth_method || (raw.api_key ? 'api_key' : expectedMethod || 'oauth'), 16).toLowerCase()
  if (method !== 'oauth' && method !== 'api_key') {
    return fail('invalid_package', 'Gemini auth_method 必须是 oauth 或 api_key')
  }
  if (expectedMethod && method !== expectedMethod) {
    return fail('credential_kind_mismatch', 'Gemini 凭证类型与 vm.auth_method 不一致')
  }
  if (method === 'api_key') {
    const apiKey = typeof raw.api_key === 'string' ? raw.api_key.trim() : ''
    if (!GEMINI_API_KEY_RE.test(apiKey)) {
      return fail('gemini_invalid_api_key', '请提供有效格式的 Gemini API Key')
    }
    return { ok: true, value: { platform: 'gemini', auth_method: 'api_key', api_key: apiKey } }
  }
  const data = isPlainObject(raw.data) ? raw.data : isPlainObject(raw.credential) ? raw.credential : raw
  const merged = isPlainObject(accountMeta)
    ? {
        ...data,
        ...(data.email || !accountMeta.email ? {} : { email: accountMeta.email }),
        ...(data.principal_email || !accountMeta.principal_email
          ? {}
          : { principal_email: accountMeta.principal_email }),
        ...(data.project_id || !accountMeta.project_id ? {} : { project_id: accountMeta.project_id }),
        ...(data.oauth_client_id || !accountMeta.oauth_client_id
          ? {}
          : { oauth_client_id: accountMeta.oauth_client_id }),
        ...(typeof data.tos_accepted === 'boolean' || typeof accountMeta.tos_accepted !== 'boolean'
          ? {}
          : { tos_accepted: accountMeta.tos_accepted }),
        ...(typeof data.is_gcp_tos === 'boolean' || typeof accountMeta.is_gcp_tos !== 'boolean'
          ? {}
          : { is_gcp_tos: accountMeta.is_gcp_tos }),
      }
    : data
  const normalized = normalizeGeminiOAuthImport(merged)
  if (!normalized) {
    return fail('gemini_oauth_import_invalid', 'Google 账号文件中的凭据格式无效')
  }
  return {
    ok: true,
    value: {
      platform: 'gemini',
      auth_method: 'oauth',
      format: cleanText(raw.format, 48) || null,
      data: cloneSafeValue(data),
      oauth: normalized,
    },
  }
}

function parseGeminiPackage(doc, vm, accountMeta, { ignoreProxy = false } = {}) {
  const credPlatform = cleanText(doc.credential?.platform, 16).toLowerCase()
  if (credPlatform && credPlatform !== 'gemini') {
    return fail('credential_kind_mismatch', 'Gemini 包不能携带其他平台凭证')
  }
  const rawMethod = cleanText(vm.auth_method || doc.credential?.auth_method || 'oauth', 16).toLowerCase()
  if (rawMethod !== 'oauth' && rawMethod !== 'api_key') {
    return fail('invalid_package', 'vm.auth_method 必须是 oauth 或 api_key')
  }
  let maxConcurrency = null
  if (has(vm, 'max_concurrency') && vm.max_concurrency != null) {
    if (!integer(vm.max_concurrency, 1, GEMINI_MAX_CONCURRENCY)) {
      return fail('gemini_invalid_concurrency', `vm.max_concurrency 必须为 1 到 ${GEMINI_MAX_CONCURRENCY} 的整数`)
    }
    maxConcurrency = vm.max_concurrency
  }
  if (has(vm, 'telemetry_enabled') && vm.telemetry_enabled != null && typeof vm.telemetry_enabled !== 'boolean') {
    return fail('invalid_package', 'vm.telemetry_enabled 必须是布尔值或 null')
  }
  const rawPolicy = vm.policy == null ? {} : vm.policy
  if (!isPlainObject(rawPolicy)) return fail('invalid_package', 'vm.policy 必须是对象')
  const policy = {}
  if (has(rawPolicy, 'weight') && rawPolicy.weight != null) {
    if (!integer(rawPolicy.weight, 1, 100)) return fail('invalid_package', 'weight 必须是 1 到 100 的整数')
    policy.weight = rawPolicy.weight
  }
  if (has(rawPolicy, 'schedule_level') && rawPolicy.schedule_level != null) {
    if (!integer(rawPolicy.schedule_level, 1, 10)) {
      return fail('invalid_package', 'schedule_level 必须是 1 到 10 的整数')
    }
    policy.schedule_level = rawPolicy.schedule_level
  }
  const proxy = ignoreProxy ? { ok: true, value: null } : parseProxy(doc.proxy)
  if (!proxy.ok) return proxy
  if (proxy.value?.kind === 'local') {
    return fail('invalid_proxy', 'Gemini 不支持本机直连出口，请提供 SOCKS5 或 HTTP 代理')
  }
  const environment = parseEnvironment(has(doc, 'environment') ? doc.environment : null, { platform: 'gemini' })
  if (!environment.ok) return environment
  const credential = parseGeminiCredential(has(doc, 'credential') ? doc.credential : null, rawMethod, accountMeta)
  if (!credential.ok) return credential
  const rawName = cleanText(vm.name, 80)
  const name = isAutoSlotDisplayName(rawName, null, null) ? '' : rawName
  return {
    ok: true,
    value: {
      id: null,
      version: doc.version,
      stateless: true,
      platform: 'gemini',
      gemini: true,
      codex: false,
      vm: {
        name,
        platform: 'gemini',
        family: 'gemini',
        runtime_type: RUNTIME_HOST,
        auth_method: rawMethod,
        max_concurrency: maxConcurrency,
        schedulable: vm.schedulable !== false,
        telemetry_enabled: typeof vm.telemetry_enabled === 'boolean' ? vm.telemetry_enabled : null,
        policy,
      },
      account: accountMeta,
      proxy: proxy.value,
      environment: environment.value,
      credential: credential.value,
    },
  }
}

export function parseVmPackage(doc, { forceStateless = false, ignoreProxy = false } = {}) {
  if (!doc || typeof doc !== 'object' || Array.isArray(doc)) return fail('invalid_package', '包必须是 JSON 对象')
  if (
    doc.type !== VM_PACKAGE_TYPE ||
    (doc.version !== VM_PACKAGE_LEGACY_VERSION && doc.version !== VM_PACKAGE_VERSION)
  ) {
    return fail('invalid_package', '不是 vm2api 单槽包')
  }
  const vm = doc.vm && typeof doc.vm === 'object' && !Array.isArray(doc.vm) ? doc.vm : null
  if (!vm) return fail('invalid_package', '缺少 vm')
  if (has(doc, 'account') && doc.account != null && !isPlainObject(doc.account)) {
    return fail('invalid_package', 'account 必须是对象或 null')
  }
  const accountMeta = isPlainObject(doc.account) ? cloneSafeValue(doc.account) : null
  const platformResolved = resolvePackagePlatform(doc)
  if (!platformResolved.ok) return platformResolved
  if (platformResolved.platform === 'gemini') {
    return parseGeminiPackage(doc, vm, accountMeta, { ignoreProxy })
  }
  const isV2 = doc.version === VM_PACKAGE_VERSION
  const hasExplicitId = has(vm, 'id') && vm.id !== null && vm.id !== undefined && String(vm.id) !== ''
  const stateless = Boolean(forceStateless || isV2 || doc.stateless === true || !hasExplicitId)
  let id = null
  if (!stateless) {
    const rawId = String(vm.id || '')
    const cleaned = rawId.replace(/[^a-zA-Z0-9_-]/g, '')
    if (cleaned !== rawId || !isValidVmId(cleaned)) return fail('invalid_id', 'vm.id 无效')
    id = cleaned
  }
  const codex = platformResolved.platform === 'openai'
  const rawRuntime = has(doc, 'runtime_type') && doc.runtime_type !== '' ? doc.runtime_type : vm.runtime_type
  let runtimeType = null
  if (rawRuntime != null && String(rawRuntime).trim() !== '') {
    runtimeType = normalizeRuntimeType(rawRuntime, null)
    if (!runtimeType) {
      return fail(
        'invalid_runtime_type',
        codex ? 'runtime_type 必须是 host、docker 或 kvm' : 'runtime_type 必须是 docker 或 kvm',
      )
    }
    if (!codex && runtimeType === RUNTIME_HOST) {
      return fail('invalid_runtime_type', '仅 OpenAI/Codex 槽位支持宿主机服务模式')
    }
  }
  const hostCodexPackage = codex && runtimeType === RUNTIME_HOST
  const hasKernel = vm.kernel != null && String(vm.kernel).trim() !== ''
  const requestedKernel = hasKernel ? normalizeOsKernel(vm.kernel) : hostCodexPackage ? null : DEFAULT_KERNEL
  if (hasKernel && !requestedKernel) {
    return fail('invalid_kernel', '未知系统')
  }
  const cragDebian13Package = !hostCodexPackage && isCragDebian13Kernel(requestedKernel)
  if (codex && (cragDebian13Package || isCragDebian13Kernel(requestedKernel))) {
    return fail('invalid_create_dataplane', 'crag-debian13 仅支持 Anthropic CRAG 槽位')
  }
  let timezone = null
  if (vm.timezone != null && String(vm.timezone).trim() !== '') {
    timezone = validTimezone(vm.timezone)
    if (!timezone) return fail('invalid_package', '时区无效')
  }
  const source = cleanText(vm.timezone_source, 16)
  if (source && source !== 'auto' && source !== 'manual' && source !== 'proxy_geo') {
    return fail('invalid_package', 'timezone_source 无效')
  }
  const engine = engineOf(vm.inference_engine)
  if (engine == null) return fail('invalid_package', 'inference_engine 无效')
  const persona = personaOf(vm.persona_preset)
  if (persona == null) return fail('invalid_package', 'persona_preset 无效')
  const dataplane = parseKernelDataplanePatch(vm.dataplane)
  if (!dataplane.ok) return fail('invalid_package', dataplane.error || 'dataplane 无效')
  const cragVersion = parseCragKernelVersionPatch(vm.crag_kernel_version)
  if (!cragVersion.ok) return fail('invalid_package', cragVersion.error || 'crag_kernel_version 无效')
  const effectiveDataplane = !codex && cragDebian13Package ? 'crag' : dataplane.value
  const effectiveCragVersion = !codex && cragDebian13Package ? cragVersion.value || 'v2' : cragVersion.value
  const policy = parsePolicy(vm.policy, codex)
  if (!policy.ok) return policy
  const proxy = ignoreProxy ? { ok: true, value: null } : parseProxy(doc.proxy)
  if (!proxy.ok) return proxy
  const environment = parseEnvironment(has(doc, 'environment') ? doc.environment : null, {
    platform: codex ? 'openai' : 'anthropic',
  })
  if (!environment.ok) return environment
  const credential = parseCredential(has(doc, 'credential') ? doc.credential : null, codex, accountMeta)
  if (!credential.ok) return credential
  const auth = normalizeAuthScheme(vm.auth_scheme)
  if (vm.auth_scheme && !auth) return fail('invalid_package', 'auth_scheme 无效')
  const rawName = cleanText(vm.name, 80)
  const name = stateless && isAutoSlotDisplayName(rawName, vm.id, null) ? '' : rawName
  return {
    ok: true,
    value: {
      id,
      version: doc.version,
      stateless,
      platform: codex ? 'openai' : 'anthropic',
      gemini: false,
      codex,
      vm: {
        name,
        platform: codex ? 'openai' : 'anthropic',
        family: codex ? 'codex' : 'claude',
        runtime_type: runtimeType,
        kernel: requestedKernel,
        timezone,
        timezone_source: source || (timezone ? 'manual' : 'auto'),
        locale: cleanText(vm.locale, 64) || STANDARD_LOCALE,
        region: cleanText(vm.region, 64) || null,
        note: cleanText(vm.note, 240),
        persona_preset: persona,
        inference_engine: engine,
        dataplane: effectiveDataplane,
        crag_kernel_version: effectiveCragVersion,
        auth_scheme: auth,
        proxy_cli_enabled: vm.proxy_cli_enabled === true,
        schedulable: vm.schedulable !== false,
        schedule_manual: vm.schedule_manual === true,
        policy: policy.value,
        seed_policy: vm.seed_policy && typeof vm.seed_policy === 'object' ? defaultSeedPolicy(vm.seed_policy) : null,
      },
      account: accountMeta,
      proxy: proxy.value,
      environment: environment.value,
      credential: credential.value,
    },
  }
}

function applyPolicy(vm, policy, codex) {
  vm.policy = { ...(vm.policy || {}), inflight: vm.policy?.inflight || 0 }
  if (has(policy, 'maxConcurrency')) {
    vm.policy.maxConcurrency = policy.maxConcurrency
    vm.policy.concurrencyOverride = policy.concurrencyOverride === true
  } else if (has(policy, 'concurrencyOverride')) {
    vm.policy.concurrencyOverride = policy.concurrencyOverride
  }
  if (has(policy, 'maxRpm')) {
    vm.policy.maxRpm = policy.maxRpm
    vm.policy.rpmOverride = policy.rpmOverride === true
  } else if (has(policy, 'rpmOverride')) {
    vm.policy.rpmOverride = policy.rpmOverride
  }
  if (codex && has(policy, 'maxSessions')) {
    vm.policy.maxSessions = policy.maxSessions
    vm.policy.sessionsOverride = policy.sessionsOverride === true
  }
  if (!codex && has(policy, 'sessionSlots')) {
    vm.policy.sessionSlots = policy.sessionSlots
    vm.policy.sessionSlotsOverride = policy.sessionSlotsOverride === true
  }
  if (!codex && has(policy, 'maxPrimarySessions')) {
    vm.policy.maxPrimarySessions = policy.maxPrimarySessions
    vm.policy.maxPrimarySessionsOverride = policy.maxPrimarySessionsOverride === true
  }
  if (!codex && has(policy, 'maxSubagentsPerSession')) {
    vm.policy.maxSubagentsPerSession = policy.maxSubagentsPerSession
    vm.policy.maxSubagentsPerSessionOverride = policy.maxSubagentsPerSessionOverride === true
  }
  if (has(policy, 'weight')) vm.policy.weight = policy.weight
  if (has(policy, 'priority')) {
    if (policy.priority == null) delete vm.policy.priority
    else vm.policy.priority = policy.priority
  }
  if (has(policy, 'quota')) {
    if (policy.quota) vm.policy.quota = policy.quota
    else delete vm.policy.quota
  }
  if (has(policy, 'allowed_models')) {
    if (Array.isArray(policy.allowed_models) && policy.allowed_models.length) {
      vm.policy.allowed_models = policy.allowed_models
    } else delete vm.policy.allowed_models
  }
  if (has(policy, 'active_hours')) {
    if (policy.active_hours) vm.policy.active_hours = policy.active_hours
    else delete vm.policy.active_hours
  }
}

function applyTraits(vm, spec) {
  const traits = spec.vm
  stampVmKind(vm, traits)
  if (traits.name) vm.name = traits.name
  vm.kernel = isHostCodexSlot(vm) ? null : traits.kernel || vm.kernel || DEFAULT_KERNEL
  if (traits.timezone) {
    vm.timezone = traits.timezone
    vm.timezone_source = traits.timezone_source || 'manual'
    if (vm.fingerprint && typeof vm.fingerprint === 'object') vm.fingerprint.timezone = traits.timezone
  } else if (traits.timezone_source) {
    vm.timezone_source = traits.timezone_source
  }
  if (traits.locale) vm.locale = traits.locale
  vm.region = traits.region
  vm.note = traits.note
  if (traits.persona_preset) vm.persona_preset = traits.persona_preset
  else delete vm.persona_preset
  if (traits.inference_engine) vm.inference_engine = traits.inference_engine
  else delete vm.inference_engine
  if (traits.dataplane) vm.dataplane = traits.dataplane
  else delete vm.dataplane
  if (traits.crag_kernel_version) vm.crag_kernel_version = traits.crag_kernel_version
  else delete vm.crag_kernel_version
  if (!spec.codex) {
    vm.claude = vm.claude && typeof vm.claude === 'object' ? vm.claude : {}
    if (traits.auth_scheme) vm.claude.auth_scheme = traits.auth_scheme
  }
  // proxy_cli_enabled follows bindVmProxy, not the package trait.
  applyPolicy(vm, traits.policy, spec.codex)
  if (traits.seed_policy) vm.seed_policy = traits.seed_policy
  vm.updated_at = new Date().toISOString()
}

function applySchedule(vm, spec, hasCredential) {
  migrateScheduleRecord(vm)
  const operatorOff = spec.vm.schedule_manual === true && spec.vm.schedulable === false
  if (operatorOff) {
    applyScheduleOff(vm, true)
    return
  }
  if (!hasCredential) {
    applyUnschedulable(vm, 'no_credential')
    return
  }
  // Importing a package is an operator action: its switch decides, and it reopens 不可调度.
  applyScheduleOff(vm, spec.vm.schedulable === false)
}

function credentialPresent(spec, vm) {
  if (spec.credential) return true
  if (spec.codex) return !!(vm.codex?.has_access || vm.codex?.has_refresh)
  return !!(vm.claude?.has_access || vm.claude?.has_refresh || vm.claude?.has_api_key)
}

async function writeCodexPackageCredential(
  projectRoot,
  id,
  vm,
  spec,
  { routingConfig = {}, codexKernelOps = {} } = {},
) {
  const accounts = spec.credential?.accounts || []
  const primary = accounts[0]
  if (!primary) return { ok: true }
  const modeFn = codexKernelOps?.getCodexKernelMode || getCodexKernelMode
  const useShared =
    modeFn() === 'shared' && (Boolean(codexKernelOps?.upsertSharedCodexAccount) || process.env.KIN_CRS_MOCK !== '1')
  if (useShared) {
    const upsertFn = codexKernelOps?.upsertSharedCodexAccount || upsertSharedCodexAccount
    const upserted = await upsertFn(vm, { projectRoot, routing: routingConfig })
    if (upserted?.ok && upserted.mode === 'shared') {
      // ABI 2 single-writer red line: hand credentials to the shared Rust kernel instead of
      // writing codex-credentials.json directly from Node.
      const enriched = enrichCodexAccountIdentity({ ...primary })
      const credential = {
        access_token: enriched.access_token || '',
        refresh_token: enriched.refresh_token || '',
        ...(enriched.id_token ? { id_token: enriched.id_token } : {}),
        ...(enriched.chatgpt_account_id ? { chatgpt_account_id: enriched.chatgpt_account_id } : {}),
        ...(enriched.email ? { email: enriched.email } : {}),
        ...(enriched.expires_at ? { expires_at: enriched.expires_at } : {}),
        ...(enriched.account_id ? { account_id: enriched.account_id } : {}),
        ...(enriched.chatgpt_plan_type ? { chatgpt_plan_type: enriched.chatgpt_plan_type } : {}),
        ...(enriched.chatgpt_subscription_active_until
          ? { chatgpt_subscription_active_until: enriched.chatgpt_subscription_active_until }
          : {}),
      }
      const target = {
        mode: 'shared',
        socketPath: upserted.socketPath,
        tokenPath: upserted.tokenPath,
        token: upserted.token,
      }
      const importFn = codexKernelOps?.importCodexAccountCredential || importCodexAccountCredential
      const imported = await importFn(target, id, {
        env_generation: upserted.envGeneration,
        credential,
      })
      if (!imported?.ok) {
        return {
          ok: false,
          status: imported?.status >= 400 && imported?.status < 600 ? imported.status : 502,
          error: {
            code: imported?.code || 'codex_credential_import_failed',
            message: String(imported?.error || imported?.code || 'codex_credential_import_failed'),
          },
        }
      }
      return { ok: true, account: enriched, viaShared: true }
    }
    const canFallbackPerSlot =
      upserted?.fallbackToPerSlot === true ||
      upserted?.reason === 'bin_missing' ||
      upserted?.reason === 'abi2_unsupported'
    if (!canFallbackPerSlot) {
      return {
        ok: false,
        status: upserted?.status >= 400 && upserted?.status < 600 ? upserted.status : 502,
        error: {
          code: upserted?.code || upserted?.reason || 'codex_shared_upsert_failed',
          message: String(upserted?.error || upserted?.reason || 'codex_shared_upsert_failed'),
        },
      }
    }
  }
  writeCodexAccounts(projectRoot, id, accounts)
  return { ok: true, account: enrichCodexAccountIdentity({ ...primary }), viaShared: false }
}

async function writeCredential(projectRoot, id, vm, spec, opts = {}) {
  if (!spec.credential) return { ok: true }
  if (spec.codex) {
    return writeCodexPackageCredential(projectRoot, id, vm, spec, opts)
  }
  const home = path.join(projectRoot, 'vms', id, 'cli-home')
  const vmPath = path.join(projectRoot, 'vms', `${id}.json`)
  const oauth = spec.credential.oauth
  let vmRecord = null
  try {
    vmRecord = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
  } catch {}
  let oauthToWrite = oauth
  let includeMachineProfile = false
  if (vmRecord && !isCodexVm(vmRecord)) {
    const hadOptIn = vmRecord.machine_profile_opt_in === true
    const ensured = ensureVmSlotMachineProfile(
      vmRecord,
      {
        accountUuid: oauth.account_uuid || null,
        email: oauth.email || null,
        orgUuid: oauth.org_uuid || null,
        timezoneHint: vmRecord.proxy?.geo?.timezone || vmRecord.timezone || undefined,
      },
      opts.machineProfileOptions || {},
    )
    if (ensured.profile) {
      vmRecord.machine_profile_opt_in = true
      includeMachineProfile = slotSupportsMachineProfileKernel(projectRoot, vmRecord, { homeDir: home })
      if (includeMachineProfile) {
        oauthToWrite = {
          ...oauth,
          machineProfile: toPublicSlotMachineProfile(ensured.profile),
        }
      } else if (oauth && typeof oauth === 'object' && ('machineProfile' in oauth || 'machine_profile' in oauth)) {
        const { machineProfile: _mp1, machine_profile: _mp2, ...restOauth } = oauth
        oauthToWrite = restOauth
      }
      if (ensured.changed || !hadOptIn) {
        vmRecord.updated_at = new Date().toISOString()
        atomicWriteJson(vmPath, vmRecord, { mode: 0o600 })
      }
    }
  }
  const accountSwapped = opts.accountSwapped === true
  const file = writeWorkerCredentialFile(home, oauthToWrite, {
    ...(includeMachineProfile ? { vm: vmRecord } : { includeMachineProfile: false }),
    inheritSubscriptionType: !accountSwapped,
  })
  if (!file) return fail('credential_required', 'Claude 包需要 access_token、refresh_token 或 api_key')
  persistOauthToVm(vmPath, oauthToWrite, {
    acceptLiveGrant: true,
    operatorImport: true,
    machineProfileOptions: opts.machineProfileOptions || null,
  })
  try {
    const saved = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
    if (saved && !isCodexVm(saved) && (saved.machine_profile?.device_id || accountSwapped)) {
      syncSlotClaudeProfileJson(home, saved, {
        workDir: '/run/kin/work',
        containerHome: slotHome(saved),
        wipeAccountState: accountSwapped,
      })
      if (accountSwapped && opts.claudeProfile) {
        seedSlotClaudeProfileSafe(home, opts.claudeProfile, { preserveIdentity: true, includeOauthAccount: false })
      }
    }
  } catch {}
  return { ok: true }
}

function applyAnthropicAccountMeta(vm, spec) {
  if (spec.codex) return
  const meta = isPlainObject(spec.account) ? spec.account : {}
  const oauth = isPlainObject(spec.credential?.oauth) ? spec.credential.oauth : {}
  vm.claude = isPlainObject(vm.claude) ? vm.claude : {}
  const email = cleanText(oauth.email || meta.email, 200)
  if (email) vm.claude.email = email
  const accountUuid = cleanText(oauth.account_uuid || meta.account_uuid, 120)
  if (accountUuid) vm.claude.account_uuid = accountUuid
  const orgUuid = cleanText(oauth.org_uuid || meta.org_uuid, 120)
  if (orgUuid) vm.claude.org_uuid = orgUuid
  const subType = cleanText(oauth.subscription_type || meta.subscription_type, 64)
  if (subType) vm.claude.subscription_type = subType
  const rlTier = cleanText(oauth.rate_limit_tier || meta.rate_limit_tier, 80)
  if (rlTier) vm.claude.rate_limit_tier = rlTier
  const acctTier = cleanText(oauth.account_tier || meta.account_tier, 32)
  if (acctTier && (vm.claude.mode || oauth.mode) !== 'apikey') vm.claude.account_tier = acctTier
  const acctTierSource = cleanText(oauth.account_tier_source || meta.account_tier_source, 32)
  if (acctTierSource && (vm.claude.mode || oauth.mode) !== 'apikey') vm.claude.account_tier_source = acctTierSource
  const oauthReg = cleanText(oauth.oauth_registration || meta.oauth_registration, 32).toLowerCase()
  if (oauthReg === 'console' || oauthReg === 'oauth') vm.claude.oauth_registration = oauthReg
  const subProfile = isPlainObject(oauth.subscription_profile)
    ? cloneSafeValue(oauth.subscription_profile)
    : isPlainObject(meta.subscription_profile)
      ? cloneSafeValue(meta.subscription_profile)
      : null
  if (subProfile) vm.claude.subscription_profile = subProfile
  const subExpiresAt = oauth.subscription_expires_at ?? meta.subscription_expires_at
  if (subExpiresAt != null && subExpiresAt !== '') {
    vm.claude.subscription_expires_at = subExpiresAt
    vm.subscription_expires_at = subExpiresAt
  }
  const baseUrl = cleanText(oauth.base_url || meta.base_url, 240)
  if ((vm.claude.mode || oauth.mode) === 'apikey' && baseUrl) vm.claude.base_url = baseUrl
}

function mirrorCodex(vm, account) {
  if (!account) return
  vm.codex = {
    ...(vm.codex && typeof vm.codex === 'object' ? vm.codex : {}),
    has_access: !!account.access_token,
    has_refresh: !!account.refresh_token,
    chatgpt_account_id: account.chatgpt_account_id || null,
    email: account.email || null,
    expires_at: account.expires_at || null,
    ...(account.chatgpt_plan_type ? { chatgpt_plan_type: account.chatgpt_plan_type } : {}),
    ...(account.chatgpt_subscription_active_until
      ? { chatgpt_subscription_active_until: account.chatgpt_subscription_active_until }
      : {}),
  }
}

/**
 * Same ownership rule as the panel bind routes: a tenant binds only its own
 * SOCKS/HTTP rows, never px-local or a platform/other-tenant row with equal credentials.
 * Runs before any file is written so a refused package leaves nothing behind.
 */
function proxyBindAllowed(spec, vm, role, proxyPool, proxyIdOverride = null, { autoAllocateProxy = false } = {}) {
  if (proxyIdOverride) {
    const existing = proxyPool.getProxyByIdWithAuth?.(proxyIdOverride)
    if (!existing) return true // rejected as 404 before any disk mutation in commitVmPackage
    if (isLocalEgressProxy(existing) && role === 'user') return false
    return canBindProxyToVm({ owner_user_id: existing.owner_user_id || null }, vm, { role })
  }
  if (autoAllocateProxy) return true
  if (!spec.proxy) return true
  let owner = null
  if (spec.proxy.kind === 'local') {
    if (role === 'user') return false
  } else {
    const found = proxyPool.findSocks?.(spec.proxy)
    owner = found ? found.owner_user_id : vm.owner_user_id || null
  }
  return canBindProxyToVm({ owner_user_id: owner }, vm, { role })
}

async function attachProxy(
  projectRoot,
  id,
  spec,
  proxyPool,
  ownerUserId,
  { proxyIdOverride = null, autoAllocateProxy = false, role = 'admin', allowPlatformProxyFallback = false } = {},
) {
  if (proxyIdOverride) {
    const target = proxyPool.getProxyByIdWithAuth?.(proxyIdOverride)
    if (!target) return fail('proxy_not_found', '指定的代理不存在')
    const bound = proxyPool.bind(target.id, id)
    if (!bound.ok) {
      const message = bound.error === 'proxy_bind_limit' ? '代理绑定数量已满' : '绑定代理失败'
      return fail(bound.error || 'proxy_bind_failed', message)
    }
    bindVmProxy(projectRoot, id, proxyPool.getProxyByIdWithAuth(bound.proxy?.id || target.id))
    return { ok: true, created: false, proxyId: bound.proxy?.id || target.id }
  }
  if (autoAllocateProxy) {
    if (typeof proxyPool?.allocateForVm !== 'function') {
      return fail('no_available_proxy', '当前无法自动分配代理')
    }
    const allocated = proxyPool.allocateForVm(id, {
      ownerUserId,
      role,
      allowPlatformFallback: role === 'admin' && allowPlatformProxyFallback === true,
    })
    if (!allocated?.id) {
      return fail('no_available_proxy', '没有可用的出口代理')
    }
    bindVmProxy(projectRoot, id, proxyPool.getProxyByIdWithAuth(allocated.id))
    return { ok: true, created: false, proxyId: allocated.id }
  }
  if (!spec.proxy) {
    proxyPool.unbindVm?.(id)
    bindVmProxy(projectRoot, id, null)
    return { ok: true, created: false, proxyId: null }
  }
  if (spec.proxy.kind === 'local') {
    const ensured = proxyPool.ensureLocal()
    const proxyId = ensured?.proxy?.id
    if (!proxyId) return fail('proxy_import_failed', '本机直连出口不可用')
    const bound = proxyPool.bind(proxyId, id)
    if (!bound.ok) return fail(bound.error || 'proxy_bind_failed', '绑定直连出口失败')
    // bind() lands a node slot on its own VPS's local row, not the control plane's.
    bindVmProxy(projectRoot, id, proxyPool.getProxyByIdWithAuth(bound.proxy?.id || proxyId))
    return { ok: true, created: false, proxyId: bound.proxy?.id || proxyId }
  }
  if (normalizeOwnerId(ownerUserId) && spec.proxy.host) {
    // A user's own proxy must not point inside this network (SSRF through the probe).
    const target = await resolveProxyTarget(spec.proxy.host)
    if (!target.ok)
      return fail(target.error, target.error === 'internal_target' ? INTERNAL_TARGET_MESSAGE : '代理地址解析不出 IP')
  }
  const ensured = proxyPool.ensureSocks(spec.proxy, { ownerUserId, label: spec.proxy.label })
  if (!ensured.ok)
    return fail(ensured.error || 'invalid_proxy', `${(spec.proxy.kind || 'socks5').toUpperCase()} 无法写入`)
  const hasFlags =
    typeof spec.proxy.domain_forward === 'boolean' || typeof spec.proxy.dns_disable_svcb_https === 'boolean'
  let flagRestore = null
  if (
    hasFlags &&
    (ensured.created || !(ensured.proxy?.bound_vm_ids?.length > 0)) &&
    typeof proxyPool.update === 'function'
  ) {
    const flagPatch = {}
    const prevFlags = {}
    if (typeof spec.proxy.domain_forward === 'boolean') {
      flagPatch.domain_forward = spec.proxy.domain_forward
      prevFlags.domain_forward = Boolean(ensured.proxy?.domain_forward)
    }
    if (typeof spec.proxy.dns_disable_svcb_https === 'boolean') {
      flagPatch.dns_disable_svcb_https = spec.proxy.dns_disable_svcb_https
      prevFlags.dns_disable_svcb_https = Boolean(ensured.proxy?.dns_disable_svcb_https)
    }
    if (!ensured.created) flagRestore = { proxyId: ensured.proxy.id, prevFlags }
    proxyPool.update(ensured.proxy.id, flagPatch)
  }
  const revertEnsuredProxy = () => {
    if (flagRestore && typeof proxyPool.update === 'function') {
      try {
        proxyPool.update(flagRestore.proxyId, flagRestore.prevFlags)
      } catch {}
    }
    if (ensured.created && typeof proxyPool.remove === 'function') {
      try {
        proxyPool.remove(ensured.proxy.id)
      } catch {}
    }
  }
  const bound = proxyPool.bind(ensured.proxy.id, id)
  if (!bound.ok) {
    revertEnsuredProxy()
    const message = bound.error === 'proxy_bind_limit' ? '代理绑定数量已满' : '绑定代理失败'
    return fail(bound.error || 'proxy_bind_failed', message)
  }
  try {
    bindVmProxy(projectRoot, id, proxyPool.getProxyByIdWithAuth(ensured.proxy.id))
  } catch (err) {
    try {
      proxyPool.unbindVm?.(id)
    } catch {}
    revertEnsuredProxy()
    throw err
  }
  return { ok: true, created: ensured.created === true, proxyId: ensured.proxy.id, flagRestore }
}

function finishControl(projectRoot, id, spec, status, { telemetryDefaultEnabled = false } = {}) {
  const file = path.join(projectRoot, 'vms', `${id}.json`)
  const vm = JSON.parse(fs.readFileSync(file, 'utf8'))
  applyTraits(vm, spec)
  applyAnthropicAccountMeta(vm, spec)
  if (telemetryDefaultEnabled === true && !isCodexVm(vm)) {
    vm.seed_policy = standardSeedPolicy(vm.seed_policy || {}, { defaultEnabled: true })
  }
  applySchedule(vm, spec, credentialPresent(spec, vm))
  vm.status = status
  // Do not reset proxy_cli_enabled: attachProxy/bindVmProxy owns it.
  vm.updated_at = new Date().toISOString()
  atomicWriteJson(file, vm, { mode: 0o600 })
  return vm
}

export function exportVmPackage(projectRoot, id, proxyPool, now = new Date()) {
  const vm = getVm(projectRoot, id)
  if (!vm) return fail('vm_not_found', 'VM not found')
  const proxyId = vm.proxy?.id || null
  const proxy = proxyId && proxyPool?.getProxyByIdWithAuth ? proxyPool.getProxyByIdWithAuth(proxyId) : null
  const label = proxyId && proxyPool?.labelOf ? proxyPool.labelOf(proxyId) : null
  const home = path.join(projectRoot, 'vms', id, 'cli-home')
  const codex = isCodexVm(vm)
  const runtimeType = runtimeKind(vm)
  const hostCodex = codex && runtimeType === RUNTIME_HOST
  let environment = null
  if (hostCodex) {
    const computerDir = path.join(projectRoot, 'data', 'computers', id)
    const computerProfile = exportPortableComputerProfile(readComputerProfile(computerDir))
    const systemFiles = fs.existsSync(path.join(computerDir, 'system')) ? collectComputerSystemFiles(computerDir) : null
    const identityJson = cleanIdentityJson(readComputerIdentityJson(computerDir))
    if (computerProfile || systemFiles || identityJson) {
      environment = {
        runtime_type: RUNTIME_HOST,
        ...(computerProfile ? { computer_profile: computerProfile } : {}),
        ...(systemFiles ? { system_files: systemFiles } : {}),
        ...(identityJson ? { identity_json: identityJson } : {}),
      }
    }
  } else {
    const fpDir = path.join(projectRoot, 'vms', id, 'kvm', 'fingerprint')
    const computerFiles = collectSlotComputerFiles(fpDir)
    const fingerprint = isPlainObject(vm.fingerprint) ? cloneSafeValue(vm.fingerprint) : null
    if (fingerprint) delete fingerprint.vm_id
    const machineProfile = !codex ? exportPortableSlotMachineProfile(vm.machine_profile) : null
    const machine = backfillMachineSpec(vm, computerFiles)
    const guestMachineId =
      readGuestMachineIdSafe(projectRoot, id) ||
      (typeof vm.fingerprint?.guest_machine_id === 'string' && GUEST_MACHINE_ID_RE.test(vm.fingerprint.guest_machine_id)
        ? vm.fingerprint.guest_machine_id.toLowerCase()
        : null) ||
      (typeof vm.machine_profile?.guest_machine_id === 'string' &&
      GUEST_MACHINE_ID_RE.test(vm.machine_profile.guest_machine_id)
        ? vm.machine_profile.guest_machine_id.toLowerCase()
        : null)
    const claudeProfile = !codex ? readSlotClaudeProfileSafe(home) : null
    if (fingerprint || machineProfile || machine || guestMachineId || computerFiles || claudeProfile) {
      environment = {
        runtime_type: runtimeType,
        ...(fingerprint ? { fingerprint } : {}),
        ...(machineProfile ? { machine_profile: machineProfile } : {}),
        ...(machine ? { machine } : {}),
        ...(guestMachineId ? { guest_machine_id: guestMachineId } : {}),
        ...(computerFiles ? { computer_files: computerFiles } : {}),
        ...(claudeProfile ? { claude_profile: claudeProfile } : {}),
      }
    }
  }
  return {
    ok: true,
    package: buildVmPackage({
      vm,
      proxy: proxy || vm.proxy,
      proxyLabel: label,
      claudeCred: codex ? null : readWorkerCredentialFile(home),
      codexAccounts: codex ? readCodexAccounts(projectRoot, id) : [],
      environment,
      stateless: true,
      version: VM_PACKAGE_VERSION,
      now,
    }),
  }
}

function resolveAccountHintsForMachineProfile(spec, vm) {
  const oauth = isPlainObject(spec.credential?.oauth) ? spec.credential.oauth : {}
  const meta = isPlainObject(spec.account) ? spec.account : {}
  const hasIncomingIdentity = Boolean(oauth.account_uuid || meta.account_uuid || oauth.email || meta.email)
  return {
    accountUuid:
      oauth.account_uuid || meta.account_uuid || (hasIncomingIdentity ? null : vm?.claude?.account_uuid) || null,
    email: oauth.email || meta.email || (hasIncomingIdentity ? null : vm?.claude?.email) || null,
    timezoneHint:
      spec.proxy?.geo?.timezone || vm?.proxy?.geo?.timezone || spec.vm?.timezone || vm?.timezone || undefined,
  }
}

function isAnthropicApiKeyCred(cred) {
  if (!isPlainObject(cred)) return false
  const mode = cleanText(cred.mode || cred.type, 32).toLowerCase()
  return mode === 'apikey' || Boolean(cred.api_key && !cred.refresh_token)
}

function isAnthropicAccountSwap(prevVm, spec, prevDiskCred = null) {
  if (spec.codex || !spec.credential?.oauth) return false
  const prevClaude = isPlainObject(prevVm?.claude) ? prevVm.claude : {}
  const disk = isPlainObject(prevDiskCred) ? prevDiskCred : {}
  const oauth = spec.credential.oauth
  const meta = isPlainObject(spec.account) ? spec.account : {}
  const nextUuid = cleanText(oauth.account_uuid || meta.account_uuid, 120).toLowerCase()
  const prevUuid = cleanText(
    prevClaude.account_uuid || prevVm?.account_uuid || disk.account_uuid || disk.accountUuid,
    120,
  ).toLowerCase()
  if (nextUuid && prevUuid && nextUuid !== prevUuid) return true
  const nextOrg = cleanText(oauth.org_uuid || meta.org_uuid, 120).toLowerCase()
  const prevOrg = cleanText(prevClaude.org_uuid || prevVm?.org_uuid || disk.org_uuid || disk.orgUuid, 120).toLowerCase()
  if (nextOrg && prevOrg && nextOrg !== prevOrg) return true
  const nextEmail = cleanText(oauth.email || meta.email, 200).toLowerCase()
  const prevEmail = cleanText(prevClaude.email || prevVm?.email || disk.email, 200).toLowerCase()
  if (nextEmail && prevEmail && nextEmail !== prevEmail) return true
  if ((prevUuid && !nextUuid && nextEmail && !prevEmail) || (nextUuid && !prevUuid && prevEmail && !nextEmail)) {
    return true
  }
  const prevMode = cleanText(prevClaude.mode || disk.mode || disk.type, 32).toLowerCase()
  const prevIsApiKey = prevMode === 'apikey' || prevClaude.has_api_key === true || isAnthropicApiKeyCred(disk)
  const prevHasCred = Boolean(
    prevMode ||
      prevClaude.has_api_key ||
      prevClaude.has_access ||
      prevClaude.has_refresh ||
      prevUuid ||
      prevOrg ||
      prevEmail ||
      disk.access_token ||
      disk.refresh_token ||
      disk.api_key,
  )
  const nextIsApiKey = isAnthropicApiKeyCred(oauth)
  if (prevHasCred && nextIsApiKey !== prevIsApiKey) return true
  if ((prevUuid || prevEmail || prevOrg) && !nextUuid && !nextEmail && !nextOrg) {
    const nextAccess = String(oauth.access_token || '').trim()
    const nextRefresh = String(oauth.refresh_token || '').trim()
    const prevAccess = String(disk.access_token || '').trim()
    const prevRefresh = String(disk.refresh_token || '').trim()
    const sameToken = Boolean(
      (nextAccess && prevAccess && nextAccess === prevAccess) ||
        (nextRefresh && prevRefresh && nextRefresh === prevRefresh),
    )
    if (!sameToken) return true
  }
  return false
}

const STALE_ANTHROPIC_IDENTITY_KEYS = [
  'email',
  'account_uuid',
  'org_uuid',
  'mode',
  'has_access',
  'has_refresh',
  'has_api_key',
  'expires_at',
  'scope',
  'subscription_type',
  'rate_limit_tier',
  'account_tier',
  'account_tier_source',
  'subscription_profile',
  'subscription_expires_at',
  'base_url',
]

export async function commitVmPackage({
  projectRoot,
  parsed,
  mode,
  targetId = null,
  owner = { role: 'admin', userId: null },
  ownerOverride = null,
  proxyPool,
  proxyIdOverride = null,
  autoAllocateProxy = false,
  allowPlatformProxyFallback = false,
  occupied = [],
  forceStateless = false,
  reserveId = null,
  integrationTokenId = null,
  telemetryDefaultEnabled = false,
  slotRegistry = null,
  lifecycleTracker = null,
  routingConfig = {},
  codexKernelOps = {},
  actor = null,
  loadSource = 'vm_package',
  machineProfileOptions = {},
}) {
  if (!parsed?.ok) {
    const errStatus = parsed?.error?.code === 'credential_kind_mismatch' ? 409 : 400
    return { ok: false, status: errStatus, error: parsed?.error || { code: 'invalid_package', message: '包无效' } }
  }
  const spec = { ...parsed.value, vm: { ...parsed.value.vm } }
  if (spec.gemini || spec.platform === 'gemini') {
    return {
      ok: false,
      status: 409,
      error: { code: 'credential_kind_mismatch', message: 'Gemini 包请通过 Gemini 导入入口导入' },
    }
  }
  // Tenants cannot read or write seed-settings; a package must not smuggle them in either.
  if (owner.role === 'user') spec.vm.seed_policy = null
  const create = mode === 'create'
  const effectiveStateless = Boolean(forceStateless || spec.stateless || !spec.id)
  if (create && effectiveStateless && isAutoSlotDisplayName(spec.vm.name, spec.id, null)) {
    spec.vm.name = ''
  }
  const hasExplicitPackageName = Boolean(spec.vm.name && String(spec.vm.name).trim())
  const vmsDir = path.join(projectRoot, 'vms')
  let id = create ? (effectiveStateless ? null : spec.id) : targetId
  let renamedFrom = null
  let releaseReservation = null
  const acquireId = (candidate) => {
    const internalRel = reservePackageVmId(vmsDir, candidate)
    if (!internalRel) return null
    if (typeof reserveId === 'function') {
      const extRel = reserveId(vmsDir, candidate)
      if (!extRel) {
        internalRel()
        return null
      }
      return () => {
        try {
          extRel()
        } finally {
          internalRel()
        }
      }
    }
    return internalRel
  }

  try {
    if (create) {
      if (effectiveStateless) {
        const extra = [...(occupied || [])]
        for (let attempt = 0; attempt < 1024; attempt++) {
          const candidate = nextFreePackageVmId(projectRoot, extra)
          const rel = acquireId(candidate)
          if (rel) {
            id = candidate
            releaseReservation = rel
            break
          }
          extra.push({ id: candidate })
        }
        if (!id || !releaseReservation) {
          return { ok: false, status: 409, error: { code: 'vm_id_busy', message: '无法分配新的顺序 VM ID' } }
        }
      } else {
        if (!isValidVmId(id)) return { ok: false, status: 400, error: { code: 'invalid_id', message: 'vm.id 无效' } }
        const existsOrBusy = fs.existsSync(path.join(vmsDir, `${id}.json`)) || !(releaseReservation = acquireId(id))
        if (existsOrBusy) {
          renamedFrom = id
          const extra = [...(occupied || []), { id: renamedFrom }]
          id = null
          for (let attempt = 0; attempt < 1024; attempt++) {
            const candidate = nextFreePackageVmId(projectRoot, extra)
            const rel = acquireId(candidate)
            if (rel) {
              id = candidate
              releaseReservation = rel
              break
            }
            extra.push({ id: candidate })
          }
          if (!id || !releaseReservation) {
            return { ok: false, status: 409, error: { code: 'vm_id_busy', message: '无法分配新的顺序 VM ID' } }
          }
          const oldLabel = slotLabel(renamedFrom)
          if (!spec.vm.name || spec.vm.name === oldLabel || spec.vm.name === renamedFrom) spec.vm.name = slotLabel(id)
        }
      }
    } else if (!isValidVmId(id)) {
      return { ok: false, status: 400, error: { code: 'invalid_id', message: 'vm.id 无效' } }
    }

    const file = path.join(vmsDir, `${id}.json`)
    const slotDir = path.join(vmsDir, id)
    const computerDir = path.join(projectRoot, 'data', 'computers', id)
    if (!create && !fs.existsSync(file)) {
      return { ok: false, status: 404, error: { code: 'vm_not_found', message: 'VM not found' } }
    }

    let status = 'stopped'
    let vm
    let fingerprintPreserved = false
    const envSpec = isPlainObject(spec.environment) ? spec.environment : null
    const createRuntimeType =
      spec.vm.runtime_type || envSpec?.runtime_type || (spec.codex ? RUNTIME_HOST : RUNTIME_DOCKER)
    const hostCodexCreate = create && spec.codex && createRuntimeType === RUNTIME_HOST
    const hasImportedIdentity = Boolean(
      !hostCodexCreate && envSpec && (envSpec.computer_files || envSpec.fingerprint || envSpec.machine_profile),
    )

    const effectiveOwnerId =
      owner.role === 'user'
        ? normalizeOwnerId(owner.userId)
        : ownerOverride !== undefined && ownerOverride !== null
          ? normalizeOwnerId(ownerOverride)
          : null

    let rollbackFilesCreated = false
    let updateMutated = false
    let prevVmRaw = null
    let prevProxyId = null
    let fileSnapshots = []
    let fpSwap = null
    let computerSwap = null
    let proxyMutated = false
    let proxyFlagRestore = null
    let createdProxyId = null
    let committed = false
    let rolledBack = false
    const fpDir = path.join(slotDir, 'kvm', 'fingerprint')
    const rollback = () => {
      if (rolledBack) return
      rolledBack = true
      if (create) {
        try {
          proxyPool?.unbindVm?.(id)
        } catch {}
        if (proxyFlagRestore && typeof proxyPool?.update === 'function') {
          try {
            proxyPool.update(proxyFlagRestore.proxyId, proxyFlagRestore.prevFlags)
          } catch {}
        }
        if (createdProxyId && typeof proxyPool?.remove === 'function') {
          try {
            proxyPool.remove(createdProxyId)
          } catch {}
        }
        if (rollbackFilesCreated) {
          try {
            if (fs.existsSync(file)) fs.unlinkSync(file)
          } catch {}
          try {
            invalidateVmSlotReadCache(projectRoot, id)
          } catch {}
          try {
            removeVmFromDb(id)
          } catch {}
          try {
            fs.rmSync(slotDir, { recursive: true, force: true })
          } catch {}
          try {
            fs.rmSync(computerDir, { recursive: true, force: true })
          } catch {}
        }
        return
      }
      if (!updateMutated) return
      if (proxyFlagRestore && typeof proxyPool?.update === 'function') {
        try {
          proxyPool.update(proxyFlagRestore.proxyId, proxyFlagRestore.prevFlags)
        } catch {}
      }
      if (proxyMutated) {
        const prevRow = prevProxyId
          ? proxyPool?.snapshot?.()?.proxies?.find((row) => row?.id === prevProxyId) ||
            proxyPool?.getProxyByIdWithAuth?.(prevProxyId)
          : null
        const stillBoundToPrev = Boolean(
          prevProxyId && Array.isArray(prevRow?.bound_vm_ids) && prevRow.bound_vm_ids.includes(id),
        )
        if (!stillBoundToPrev) {
          try {
            proxyPool?.unbindVm?.(id)
          } catch {}
        }
        if (createdProxyId && typeof proxyPool?.remove === 'function') {
          try {
            proxyPool.remove(createdProxyId)
          } catch {}
        }
        if (prevProxyId && !stillBoundToPrev && typeof proxyPool?.bind === 'function') {
          try {
            proxyPool.bind(prevProxyId, id, { force: true })
          } catch {}
        }
      }
      if (fpSwap?.replaced) {
        try {
          fs.rmSync(fpDir, { recursive: true, force: true })
        } catch {}
        if (fpSwap.existed && fpSwap.backupDir && fs.existsSync(fpSwap.backupDir)) {
          try {
            fs.renameSync(fpSwap.backupDir, fpDir)
          } catch {}
        }
      }
      if (computerSwap?.replaced) {
        try {
          fs.rmSync(computerDir, { recursive: true, force: true })
        } catch {}
        if (computerSwap.existed && computerSwap.backupDir && fs.existsSync(computerSwap.backupDir)) {
          try {
            fs.renameSync(computerSwap.backupDir, computerDir)
          } catch {}
        }
      }
      for (const snap of fileSnapshots) {
        try {
          restoreFileEntry(snap)
        } catch {}
      }
      if (prevVmRaw !== null) {
        try {
          atomicWriteJson(file, prevVmRaw, { mode: 0o600 })
        } catch {}
      }
      try {
        invalidateVmSlotReadCache(projectRoot, id)
      } catch {}
    }
    const cleanupBackups = () => {
      for (const backupDir of [fpSwap?.backupDir, computerSwap?.backupDir]) {
        if (!backupDir) continue
        try {
          fs.rmSync(backupDir, { recursive: true, force: true })
        } catch {}
      }
    }

    if (create) {
      const existing = listVms(projectRoot)
      const shouldGenerateFp = !hostCodexCreate && !hasImportedIdentity
      const generated = shouldGenerateFp
        ? assignComputerFingerprint(
            projectRoot,
            {
              id,
              kernel: spec.vm.kernel || DEFAULT_KERNEL,
              timezone: spec.vm.timezone,
              locale: spec.vm.locale,
              runtime: { type: createRuntimeType },
            },
            { taken: takenFingerprintKeys(existing) },
          )
        : null
      if (generated) rollbackFilesCreated = true
      const baseMachine = !hostCodexCreate
        ? resolveMachineSpec({ config: normalizeVmConfig(), runtime: createRuntimeType })
        : null
      const mergedMachine =
        baseMachine && envSpec?.machine ? { ...baseMachine, ...cloneSafeValue(envSpec.machine) } : baseMachine
      const importedFp = envSpec?.fingerprint ? cloneSafeValue(envSpec.fingerprint) : null
      const useMachineProfileOptIn = !spec.codex && (Boolean(envSpec?.machine_profile) || !hasImportedIdentity)
      vm = {
        id,
        name: spec.vm.name || id,
        status: 'stopped',
        kernel: hostCodexCreate ? null : spec.vm.kernel || DEFAULT_KERNEL,
        timezone:
          generated?.timezone ?? spec.vm.timezone ?? importedFp?.timezone ?? envSpec?.machine_profile?.timezone ?? null,
        timezone_source: spec.vm.timezone ? 'manual' : 'auto',
        locale:
          generated?.locale ||
          spec.vm.locale ||
          importedFp?.locale ||
          envSpec?.machine_profile?.locale ||
          STANDARD_LOCALE,
        region: null,
        note: '',
        proxy: null,
        policy: {
          maxConcurrency: 0,
          concurrencyOverride: false,
          maxRpm: 0,
          rpmOverride: false,
          weight: 10,
          inflight: 0,
        },
        ...(generated ? { fingerprint: applyGeneratedFingerprint({}, generated) } : {}),
        ...(importedFp ? { fingerprint: importedFp } : {}),
        stats: {},
        created_at: new Date().toISOString(),
        updated_at: new Date().toISOString(),
        schedulable: false,
        schedule_disabled_reason: 'no_credential',
        unschedulable: { reason: 'no_credential', detail: null, at: new Date().toISOString() },
        proxy_cli_enabled: false,
        proxy_required: false,
        seed_policy: standardSeedPolicy({}, { defaultEnabled: telemetryDefaultEnabled === true }),
        runtime: { type: createRuntimeType },
        ...(mergedMachine ? { machine: mergedMachine } : {}),
        ...(!spec.codex ? { machine_profile_opt_in: useMachineProfileOptIn } : {}),
        owner_user_id: effectiveOwnerId,
        origin: owner.role === 'user' ? VM_ORIGIN.userCreated : VM_ORIGIN.platform,
        ...(integrationTokenId ? { integration_token_id: String(integrationTokenId) } : {}),
      }
      if (!spec.codex && envSpec?.machine_profile) {
        const restoredMp = restoreSlotMachineProfile(
          envSpec.machine_profile,
          resolveAccountHintsForMachineProfile(spec, vm),
          { ...machineProfileOptions, fallbackSeed: id },
        )
        if (!restoredMp) {
          rollback()
          return { ok: false, status: 400, error: { code: 'invalid_environment', message: 'machine_profile 无效' } }
        }
        vm.machine_profile = restoredMp
        syncProfileReseedNonce(vm, restoredMp)
        vm.fingerprint = projectProfileToVmFingerprint(restoredMp, vm.fingerprint || {})
        fingerprintPreserved = true
      }
      if (generated && envSpec?.guest_machine_id && vm.fingerprint) {
        vm.fingerprint.guest_machine_id = envSpec.guest_machine_id
      }
      if (importedFp || envSpec?.machine || envSpec?.guest_machine_id) {
        fingerprintPreserved = true
      }
      fs.mkdirSync(path.dirname(file), { recursive: true })
    } else {
      prevVmRaw = fs.readFileSync(file, 'utf8')
      vm = JSON.parse(prevVmRaw)
      prevProxyId =
        vm.proxy?.id ||
        proxyPool
          ?.snapshot?.()
          ?.proxies?.find((row) => Array.isArray(row?.bound_vm_ids) && row.bound_vm_ids.includes(id))?.id ||
        null
      if (vm.node_id) {
        return {
          ok: false,
          status: 409,
          error: { code: 'remote_unsupported', message: '集群节点上的虚拟机不能用包写回' },
        }
      }
      if (isCodexVm(vm) !== spec.codex) {
        return {
          ok: false,
          status: 409,
          error: { code: 'credential_kind_mismatch', message: '不能把包写到不同平台的槽' },
        }
      }
      status = vm.status || 'stopped'
    }

    if (proxyIdOverride && !proxyPool?.getProxyByIdWithAuth?.(proxyIdOverride)) {
      rollback()
      return { ok: false, status: 404, error: { code: 'proxy_not_found', message: '指定的代理不存在' } }
    }
    if (!proxyBindAllowed(spec, vm, owner.role, proxyPool, proxyIdOverride, { autoAllocateProxy })) {
      rollback()
      return { ok: false, status: 403, error: { code: 'proxy_forbidden', message: '无权绑定这个出口' } }
    }

    const prevDiskCred = !create && !spec.codex ? readWorkerCredentialFile(path.join(slotDir, 'cli-home')) : null
    const accountSwapped = !create && isAnthropicAccountSwap(vm, spec, prevDiskCred)
    if (accountSwapped) {
      vm.claude = isPlainObject(vm.claude) ? { ...vm.claude } : {}
      for (const key of STALE_ANTHROPIC_IDENTITY_KEYS) delete vm.claude[key]
      delete vm.email
      delete vm.account_uuid
      delete vm.org_uuid
      delete vm.subscription_expires_at
    }

    if (!create && envSpec && !isHostCodexSlot(vm)) {
      if (envSpec.fingerprint) {
        vm.fingerprint = cloneSafeValue(envSpec.fingerprint)
        fingerprintPreserved = true
      }
      if (envSpec.machine) {
        vm.machine = { ...(isPlainObject(vm.machine) ? vm.machine : {}), ...cloneSafeValue(envSpec.machine) }
        fingerprintPreserved = true
      }
      if (!spec.codex && envSpec.machine_profile) {
        const restoredMp = restoreSlotMachineProfile(
          envSpec.machine_profile,
          resolveAccountHintsForMachineProfile(spec, vm),
          { ...machineProfileOptions, fallbackSeed: id },
        )
        if (!restoredMp) {
          return { ok: false, status: 400, error: { code: 'invalid_environment', message: 'machine_profile 无效' } }
        }
        vm.machine_profile = restoredMp
        syncProfileReseedNonce(vm, restoredMp, { clearWhenEmpty: true })
        vm.machine_profile_opt_in = true
        vm.fingerprint = projectProfileToVmFingerprint(restoredMp, vm.fingerprint || {})
        fingerprintPreserved = true
      }
    }

    applyTraits(vm, spec)
    applyAnthropicAccountMeta(vm, spec)
    if (create && telemetryDefaultEnabled === true && !isCodexVm(vm)) {
      vm.seed_policy = standardSeedPolicy(vm.seed_policy || {}, { defaultEnabled: true })
    }
    if (create) applySchedule(vm, spec, false)
    if (!create) {
      const cliHome = path.join(slotDir, 'cli-home')
      fileSnapshots = [
        snapshotFileEntry(path.join(slotDir, 'machine-id')),
        snapshotFileEntry(path.join(slotDir, 'codex-credentials.json')),
        snapshotFileEntry(path.join(cliHome, '.claude.json')),
        snapshotFileEntry(path.join(cliHome, '.claude', '.claude.json')),
        snapshotFileEntry(path.join(cliHome, '.claude', 'credentials.json')),
        snapshotFileEntry(path.join(cliHome, '.claude', '.credentials.json')),
      ].filter(Boolean)
      updateMutated = true
    }
    rollbackFilesCreated = true
    try {
      atomicWriteJson(file, vm, { mode: 0o600 })

      const isHostCodexTarget = isHostCodexSlot(vm)
      if (isHostCodexTarget && (create || envSpec?.computer_profile)) {
        try {
          if (!create && envSpec?.computer_profile) {
            const compSt = assertNoSymlinkAt(computerDir)
            if (compSt && !compSt.isDirectory()) {
              const err = new Error('computer directory is not a directory')
              err.code = 'invalid_computer_file'
              throw err
            }
            if (compSt) {
              const backupDir = path.join(
                path.dirname(computerDir),
                `.${id}.bak.${process.pid}.${crypto.randomBytes(4).toString('hex')}`,
              )
              fs.renameSync(computerDir, backupDir)
              computerSwap = { existed: true, backupDir, replaced: true }
            } else {
              computerSwap = { existed: false, backupDir: null, replaced: true }
            }
          }
          let codexIdentity
          if (envSpec?.computer_profile) {
            codexIdentity = materializeUnifiedComputerIdentity({
              outDir: computerDir,
              envId: id,
              provider: 'codex',
              computerProfile: envSpec.computer_profile,
              systemFiles: envSpec.system_files || null,
              identityJson: envSpec.identity_json || null,
              proxyGeo: spec.proxy?.geo || null,
            })
            fingerprintPreserved = true
          } else {
            codexIdentity = createUnifiedComputerIdentity({
              projectRoot,
              envId: id,
              outDir: computerDir,
              provider: 'codex',
              platform: 'linux',
              explicitGeo:
                vm.timezone || vm.locale
                  ? {
                      ...(vm.timezone ? { timezone: vm.timezone } : {}),
                      ...(vm.locale ? { locale: vm.locale } : {}),
                    }
                  : null,
              fingerprintRev: 1,
            })
          }
          const installationId = codexIdentity?.profile?.device?.installation_id || null
          if (installationId) {
            vm.device_id = installationId
            vm.codex = {
              ...(vm.codex && typeof vm.codex === 'object' ? vm.codex : {}),
              installation_id: installationId,
            }
          }
          if (!vm.timezone && codexIdentity?.profile?.device?.timezone) {
            vm.timezone = codexIdentity.profile.device.timezone
          }
          if (codexIdentity?.profile?.device?.locale) {
            vm.locale = codexIdentity.profile.device.locale
          }
          atomicWriteJson(file, vm, { mode: 0o600 })
        } catch (err) {
          rollback()
          return {
            ok: false,
            status: 400,
            error: {
              code: err?.code || 'computer_create_failed',
              message: String(err?.message || err),
            },
          }
        }
      } else if (!isHostCodexTarget) {
        if (envSpec?.computer_files) {
          try {
            if (create) {
              const restoredCount = restoreSlotComputerFiles(fpDir, envSpec.computer_files)
              if (restoredCount > 0) fingerprintPreserved = true
            } else {
              const swapped = replaceSlotComputerFiles(fpDir, envSpec.computer_files)
              fpSwap = swapped
              if (swapped.count > 0) fingerprintPreserved = true
            }
          } catch (err) {
            rollback()
            return {
              ok: false,
              status: 400,
              error: {
                code: err?.code || 'invalid_environment',
                message: String(err?.message || err),
              },
            }
          }
        }
        const guestMachineId =
          envSpec?.guest_machine_id || vm.fingerprint?.guest_machine_id || vm.machine_profile?.guest_machine_id
        if (create || envSpec?.guest_machine_id) {
          try {
            const midPath = writeGuestMachineIdFile(projectRoot, id, guestMachineId)
            if (process.platform !== 'win32' && midPath) {
              const midSt = assertNoSymlinkAt(midPath)
              if (midSt?.isFile()) fs.chmodSync(midPath, 0o644)
            }
          } catch {}
        }
        if (create) {
          try {
            seedFreshCliHome(projectRoot, vm)
          } catch {}
        }
        if (!spec.codex && envSpec?.claude_profile) {
          const incomingOauth = spec.credential?.oauth || null
          const profileAcctUuid = cleanText(envSpec.claude_profile?.oauthAccount?.accountUuid, 120).toLowerCase()
          const incomingAcctUuid = cleanText(
            incomingOauth?.account_uuid || spec.account?.account_uuid,
            120,
          ).toLowerCase()
          const allowProfileOauthAccount =
            !accountSwapped &&
            !isAnthropicApiKeyCred(incomingOauth) &&
            (!incomingOauth ||
              (Boolean(incomingAcctUuid) && (!profileAcctUuid || profileAcctUuid === incomingAcctUuid)))
          seedSlotClaudeProfileSafe(path.join(slotDir, 'cli-home'), envSpec.claude_profile, {
            replace: accountSwapped,
            includeOauthAccount: allowProfileOauthAccount,
          })
        }
      }

      proxyMutated = true
      const attached = await attachProxy(projectRoot, id, spec, proxyPool, vm.owner_user_id || null, {
        proxyIdOverride,
        autoAllocateProxy,
        role: owner.role,
        allowPlatformProxyFallback,
      })
      if (!attached.ok) {
        rollback()
        const errCode = attached.error?.code
        const errStatus = errCode === 'proxy_not_found' ? 404 : errCode === 'no_available_proxy' ? 409 : 400
        return { ok: false, status: errStatus, error: attached.error }
      }
      if (attached.created) createdProxyId = attached.proxyId
      if (attached.flagRestore) proxyFlagRestore = attached.flagRestore

      let saved = getVm(projectRoot, id) || vm
      let syncedTimezone = null
      let syncedTimezoneSource = null
      if (isHostCodexSlot(saved) && saved.proxy) {
        const existingProfile = readComputerProfile(computerDir)
        if (existingProfile) {
          const { proxyGeo, ip: boundIp } = resolveProxyGeoAndIp(proxyPool, saved.proxy?.id, saved.proxy)
          const preservedGeo =
            fingerprintPreserved && existingProfile.egress?.geo?.timezone ? existingProfile.egress.geo : null
          try {
            if (!create && !computerSwap) {
              const compSt = assertNoSymlinkAt(computerDir)
              if (compSt?.isDirectory()) {
                const backupDir = path.join(
                  path.dirname(computerDir),
                  `.${id}.bak.${process.pid}.${crypto.randomBytes(4).toString('hex')}`,
                )
                try {
                  copyDirNoSymlinks(computerDir, backupDir)
                } catch (copyErr) {
                  try {
                    fs.rmSync(backupDir, { recursive: true, force: true })
                  } catch {}
                  throw copyErr
                }
                computerSwap = { existed: true, backupDir, replaced: true }
              }
            }
            const synced = syncUnifiedIdentityNetwork({
              computerDir,
              existingProfile,
              requestIp: boundIp,
              proxyGeo: proxyGeo || spec.proxy?.geo || null,
              ...(preservedGeo && !proxyGeo ? { explicitGeo: preservedGeo } : {}),
            })
            if (!spec.vm.timezone && synced?.profile?.egress?.geo?.timezone) {
              syncedTimezone = synced.profile.egress.geo.timezone
              syncedTimezoneSource = proxyGeo ? 'proxy_geo' : saved.timezone_source
              saved.timezone = syncedTimezone
              saved.timezone_source = syncedTimezoneSource
              saved.updated_at = new Date().toISOString()
              atomicWriteJson(file, saved, { mode: 0o600 })
            }
          } catch (err) {
            rollback()
            return {
              ok: false,
              status: 500,
              error: {
                code: err?.code || 'identity_network_sync_failed',
                message: String(err?.message || err),
              },
            }
          }
        }
      }
      const written = await writeCredential(projectRoot, id, saved, spec, {
        routingConfig,
        codexKernelOps,
        machineProfileOptions,
        accountSwapped,
        claudeProfile: envSpec?.claude_profile || null,
      })
      if (!written.ok) {
        rollback()
        return { ok: false, status: written.status || 400, error: written.error }
      }
      saved = finishControl(projectRoot, id, spec, status, { telemetryDefaultEnabled })
      if (written.account) mirrorCodex(saved, written.account)
      if (integrationTokenId && create) saved.integration_token_id = String(integrationTokenId)
      if (syncedTimezone && !spec.vm.timezone) {
        saved.timezone = syncedTimezone
        saved.timezone_source = syncedTimezoneSource
      }
      const prevPendingAutoStop = !create && saved?.auto_stop?.state === 'pending' ? { ...saved.auto_stop } : null
      if (spec.credential && saved.auto_stop) {
        delete saved.auto_stop
      }
      // Flag already follows the bound exit from attachProxy.
      saved.updated_at = new Date().toISOString()
      atomicWriteJson(file, saved, { mode: 0o600 })
      committed = true
      if (prevPendingAutoStop && saved.auto_stop?.state !== 'pending') {
        try {
          const provider = spec.codex ? 'openai' : 'anthropic'
          const email = spec.codex
            ? saved.codex?.email || written.account?.email || null
            : saved.claude?.email || spec.credential?.oauth?.email || null
          lifecycleTracker?.recordEvent?.({
            slotId: id,
            provider,
            slotCode: saved.slot_code || null,
            email,
            ownerUserId: saved.owner_user_id || null,
            eventType: 'auto_close_cancelled',
            reason: 'vm_package_import',
            detail: prevPendingAutoStop.reason || null,
            actor: actor || 'operator',
            meta: {
              death_reason: prevPendingAutoStop.reason || null,
              detected_at: prevPendingAutoStop.detected_at || null,
              previous_due_at: prevPendingAutoStop.due_at || null,
            },
            idempotencyKey: `auto_close_cancelled:${id}:${prevPendingAutoStop.detected_at || saved.updated_at}:vm_package_import`,
          })
        } catch {}
      }
      try {
        const provider = spec.codex ? 'openai' : 'anthropic'
        const email = spec.codex
          ? saved.codex?.email || written.account?.email || null
          : saved.claude?.email || spec.credential?.oauth?.email || null
        const ensuredSlot = slotRegistry?.ensureSlot?.({
          rawId: id,
          provider,
          email,
          displayName: create && !hasExplicitPackageName ? null : saved.name || null,
        })
        if (ensuredSlot?.slot_code) {
          const nextName = resolveMigratedVmName(
            create && !hasExplicitPackageName ? '' : saved.name,
            id,
            ensuredSlot.slot_code,
          )
          if (
            saved.slot_code !== ensuredSlot.slot_code ||
            saved.slot_seq !== ensuredSlot.slot_seq ||
            saved.name !== nextName
          ) {
            saved.slot_code = ensuredSlot.slot_code
            saved.slot_seq = ensuredSlot.slot_seq
            saved.name = nextName
            saved.updated_at = new Date().toISOString()
            atomicWriteJson(file, saved, { mode: 0o600 })
            slotRegistry?.syncSlotMetadata?.({ rawId: id, provider, displayName: nextName })
          }
        }
        if (lifecycleTracker && spec.credential) {
          if (spec.codex && written.account) {
            const credKey =
              deriveCredentialKey({
                provider: 'openai',
                chatgptAccountId: written.account.chatgpt_account_id || saved.codex?.chatgpt_account_id || null,
                email,
                secretMaterial: written.account.refresh_token || written.account.access_token || null,
                authMethod: 'oauth',
              }) || `openai:slot:${id}`
            lifecycleTracker.onCredentialLoaded({
              slotId: id,
              provider: 'openai',
              credentialKey: credKey,
              authMethod: 'oauth',
              externalAccountId: written.account.chatgpt_account_id || saved.codex?.chatgpt_account_id || null,
              email,
              ownerUserId: saved.owner_user_id || null,
              loadSource: loadSource || 'vm_package',
              actor: actor || 'operator',
              state: 'normal',
              isHealthy: saved.schedulable !== false,
              slotCode: ensuredSlot?.slot_code || null,
            })
          } else if (!spec.codex && spec.credential.oauth) {
            const oauth = spec.credential.oauth
            const authMethod = oauth.mode || saved.claude?.mode || 'oauth'
            const credKey =
              deriveCredentialKey({
                provider: 'anthropic',
                accountUuid: saved.claude?.account_uuid || oauth.account_uuid || null,
                email,
                secretMaterial: oauth.api_key || oauth.refresh_token || oauth.access_token || null,
                authMethod,
              }) || `anthropic:slot:${id}`
            lifecycleTracker.onCredentialLoaded({
              slotId: id,
              provider: 'anthropic',
              credentialKey: credKey,
              authMethod,
              externalAccountId: saved.claude?.account_uuid || oauth.account_uuid || null,
              email,
              ownerUserId: saved.owner_user_id || null,
              loadSource: loadSource || 'vm_package',
              actor: actor || 'operator',
              state: 'ok',
              isHealthy: saved.schedulable !== false,
              slotCode: ensuredSlot?.slot_code || null,
            })
          }
        }
      } catch {}
      return {
        ok: true,
        status: create ? 201 : 200,
        vm: saved,
        renamed_from: renamedFrom,
        fingerprint_preserved: fingerprintPreserved,
        proxy_created: attached.created === true,
      }
    } catch (err) {
      if (!committed) rollback()
      throw err
    } finally {
      if (!committed) rollback()
      cleanupBackups()
    }
  } finally {
    releaseReservation?.()
  }
}

function slotLabel(id) {
  const n = parseVmIndex(id)
  return n ? padVm(n) : String(id || '')
}

function nextFreePackageVmId(projectRoot, extra = []) {
  const existing = listVms(projectRoot)
  let n = nextNumericIndex([...(existing || []), ...(extra || [])])
  for (;;) {
    const id = `vm-${padVm(n)}`
    if (isValidVmId(id) && !fs.existsSync(path.join(projectRoot, 'vms', `${id}.json`))) return id
    n += 1
  }
}
