/**
 * Safe vm.json / slot-file writes (T7).
 *
 * - atomicWriteJson: write to a temp file in the same dir then rename, so a
 *   concurrent reader (or a crash mid-write) never sees a torn/partial file.
 * - withVmLock: per-path async mutex to serialize read-modify-write sequences
 *   that span `await` boundaries (e.g. the admin sessionKey import path).
 * - writeJsonIfChanged: skip the write entirely when the on-disk content is
 *   byte-identical, cutting per-request write amplification.
 */
import fs from 'node:fs'
import path from 'node:path'
import crypto from 'node:crypto'
import { fileURLToPath } from 'node:url'

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..', '..')

/**
 * Names inside `vms/` that are not slot records: `active.json` is the active
 * pointer, `<id>-chat.json` is a test-chat side file, and `create`/`import`
 * collide with the `/api/panel/vms/:id` route segments.
 */
const RESERVED_VM_IDS = new Set(['active', 'create', 'create-options', 'import', 'package'])

/** True when `id` must not be used for a slot record. */
export function isReservedVmId(id) {
  const s = String(id || '').toLowerCase()
  return !s || RESERVED_VM_IDS.has(s) || s.endsWith('-chat')
}

/** Slot ids are filename-safe (`[A-Za-z0-9_-]`) and never a reserved name. */
export function isValidVmId(id) {
  return /^[A-Za-z0-9_-]+$/.test(String(id || '')) && !isReservedVmId(id)
}

/** Docker runtime name shared by record reservation and runtime operations. */
export function vmContainerName(id) {
  return `kin-${String(id || '').replace(/^vm-/, '')}`
}

/** Existing record whose Docker runtime name aliases `id`, excluding one record when requested. */
export function findVmContainerNameCollision(dir, id, { excludeId = null } = {}) {
  const wanted = vmContainerName(id)
  for (const base of listVmRecordFiles(dir)) {
    const existingId = base.slice(0, -5)
    if (existingId === excludeId) continue
    if (vmContainerName(existingId) === wanted) return existingId
  }
  return null
}

/** True for a `vms/<id>.json` slot record — any id, not just `vm-` prefixed. */
export function isVmRecordFile(base) {
  const name = String(base || '')
  if (!name.endsWith('.json') || name.startsWith('.')) return false
  return !isReservedVmId(name.slice(0, -5))
}

/** Slot record file names inside `dir` (missing/unreadable dir → `[]`). */
export function listVmRecordFiles(dir) {
  try {
    return fs.readdirSync(dir).filter(isVmRecordFile)
  } catch {
    return []
  }
}

/* --------------------------------------------------------------------------
 * Slot-record read cache.
 *
 * A scheduling attempt reads every slot record, and the pool re-runs the
 * attempt on every request, retry and failover. Caching UTF-8 text (never a
 * parsed object) keyed by path + statSignature(dev:ino:size:mtimeNs:ctimeNs)
 * avoids repeating those decodes while the on-disk identity is unchanged.
 * Using bigint stat with ctimeNs catches same-size external rewrites even
 * when mtime is preserved or restored. Callers always receive a newly
 * parsed object, so mutating a returned record cannot poison the next read.
 *
 * `KIN_VM_READ_CACHE_MS=0` disables the cache (escape hatch). The name is
 * historical; the value is only an on/off switch, not a TTL. Capacity is a
 * fixed LRU so deleted paths cannot accumulate without bound.
 * ------------------------------------------------------------------------ */
const readCache = new Map()

/** Conservative bound: a large fleet of records + credential files, LRU. */
export const VM_READ_CACHE_MAX_ENTRIES = 16384

const readCacheEnabled = (() => {
  const raw = process.env.KIN_VM_READ_CACHE_MS
  if (raw == null || raw === '') return true
  const value = Number(raw)
  return Number.isFinite(value) ? value > 0 : true
})()

function isNotFound(err) {
  return err && err.code === 'ENOENT'
}

function statSignature(stat) {
  return `${stat.dev}:${stat.ino}:${stat.size}:${stat.mtimeNs}:${stat.ctimeNs}`
}

function putReadCache(file, entry) {
  if (readCache.has(file)) readCache.delete(file)
  readCache.set(file, entry)
  if (readCache.size <= VM_READ_CACHE_MAX_ENTRIES) return
  const oldest = readCache.keys().next().value
  if (oldest !== undefined && oldest !== file) readCache.delete(oldest)
}

/** File text for `file`. Missing file → null; other I/O throws. */
export function readFileCached(file) {
  if (!readCacheEnabled) {
    try {
      return fs.readFileSync(file, 'utf8')
    } catch (err) {
      if (isNotFound(err)) return null
      throw err
    }
  }
  let stat
  try {
    stat = fs.statSync(file, { bigint: true })
  } catch (err) {
    readCache.delete(file)
    if (isNotFound(err)) return null
    throw err
  }
  const sig = statSignature(stat)
  const hit = readCache.get(file)
  if (hit && hit.sig === sig) {
    putReadCache(file, hit)
    return hit.text
  }
  let text
  try {
    text = fs.readFileSync(file, 'utf8')
  } catch (err) {
    readCache.delete(file)
    if (isNotFound(err)) return null
    throw err
  }
  putReadCache(file, { sig, text })
  return text
}

/*
 * Shared parse cache for hot-path config files (routing.json).
 *
 * In-process writers go through atomicWriteJson, which invalidates the entry
 * after the rename; the next read re-parses lazily. Writers outside the process
 * (scp, manual edits, other processes) send no notice, so every read still does
 * one stat and compares dev/ino/size/mtimeNs/ctimeNs. ctime moves on any content
 * or utimes change, so a same-size swap with a restored mtime is still caught.
 *
 * The returned object is deep-frozen and shared across callers: read it, never
 * mutate it. Copy first when a caller needs a modified version.
 */
const parsedJsonCache = new Map()

function deepFreeze(value) {
  if (!value || typeof value !== 'object' || Object.isFrozen(value)) return value
  for (const child of Object.values(value)) deepFreeze(child)
  return Object.freeze(value)
}

function parseFrozen(file) {
  let text
  try {
    text = fs.readFileSync(file, 'utf8')
  } catch (err) {
    if (isNotFound(err)) return null
    throw err
  }
  return deepFreeze(JSON.parse(text))
}

/**
 * Parsed JSON shared across callers as one deep-frozen object. Missing file → null;
 * corrupt JSON throws (and drops any stale entry) so each caller keeps its own fallback.
 */
export function readJsonParsedCached(file) {
  if (!readCacheEnabled) return parseFrozen(file)
  let stat
  try {
    stat = fs.statSync(file, { bigint: true })
  } catch (err) {
    parsedJsonCache.delete(file)
    if (isNotFound(err)) return null
    throw err
  }
  const sig = statSignature(stat)
  const hit = parsedJsonCache.get(file)
  if (hit && hit.sig === sig) return hit.doc
  parsedJsonCache.delete(file)
  const doc = parseFrozen(file)
  if (doc != null) parsedJsonCache.set(file, { sig, doc })
  return doc
}

/** Parsed JSON for `file`. Missing file → null; corrupt JSON and other I/O throw. */
export function readJsonCached(file) {
  const text = readFileCached(file)
  if (text == null) return null
  return JSON.parse(text)
}

/** Drop one path (or the whole cache). Returns whether a path entry was present. */
export function invalidateReadCache(file = null) {
  if (!file) {
    readCache.clear()
    parsedJsonCache.clear()
    return
  }
  parsedJsonCache.delete(file)
  return readCache.delete(file)
}

/** Drop the slot record and any cached files under `vms/<id>/` (credentials). */
export function invalidateVmSlotReadCache(projectRoot, id) {
  if (!projectRoot || !id) return
  invalidateReadCache(path.join(projectRoot, 'vms', `${id}.json`))
  const home = path.join(projectRoot, 'vms', id)
  const prefix = home + path.sep
  for (const file of readCache.keys()) {
    if (file === home || file.startsWith(prefix)) readCache.delete(file)
  }
}

const locks = new Map()
const pendingLocks = new Map()

/** Includes queued operations: connection changes must not interrupt an awaiting VM mutation. */
export function vmLockBusy(key) {
  return (pendingLocks.get(key) || 0) > 0
}

/**
 * Optional post-write hook (installed by lib/vm-db-sync.mjs) so every
 * vm.json write is mirrored into the SQLite `vms` table. Kept as a
 * registration seam to avoid an import cycle and to keep unit tests
 * (no DB) behavior-identical.
 */
const VM_WRITE_HOOK_WARN_THROTTLE_MS = 30_000
let vmWriteHook = null
let vmWriteHookFailureCount = 0
const vmWriteHookLastWarnAt = new Map()

export function getVmWriteHookFailureCount() {
  return vmWriteHookFailureCount
}

export function setVmWriteHook(fn) {
  vmWriteHook = typeof fn === 'function' ? fn : null
  vmWriteHookLastWarnAt.clear()
}

function notifyVmWrite(filePath, parsedOrData) {
  if (!vmWriteHook) return
  try {
    vmWriteHook(filePath, parsedOrData)
  } catch (err) {
    vmWriteHookFailureCount += 1
    const key = String(filePath || '')
    const now = Date.now()
    const last = vmWriteHookLastWarnAt.get(key) || 0
    if (now - last >= VM_WRITE_HOOK_WARN_THROTTLE_MS) {
      vmWriteHookLastWarnAt.set(key, now)
      if (vmWriteHookLastWarnAt.size > VM_READ_CACHE_MAX_ENTRIES) {
        const oldest = vmWriteHookLastWarnAt.keys().next().value
        if (oldest !== undefined) vmWriteHookLastWarnAt.delete(oldest)
      }
      console.warn(
        `[vm-file] write hook failed for ${path.basename(key) || key} (failures=${vmWriteHookFailureCount}): ${err?.message || err}`,
      )
    }
  }
}

export function withVmLock(key, fn) {
  const prev = locks.get(key) || Promise.resolve()
  pendingLocks.set(key, (pendingLocks.get(key) || 0) + 1)
  const run = prev.then(fn, fn).finally(() => {
    const pending = pendingLocks.get(key) - 1
    if (pending) pendingLocks.set(key, pending)
    else pendingLocks.delete(key)
  })
  // Keep the chain alive but never reject the stored promise.
  locks.set(
    key,
    run.then(
      () => {},
      () => {},
    ),
  )
  return run
}

function writeAtomicText(filePath, data, parsedOrData, { mode } = {}) {
  const dir = path.dirname(filePath)
  const tmp = path.join(dir, `.${path.basename(filePath)}.${process.pid}.${crypto.randomBytes(4).toString('hex')}.tmp`)
  const opts = mode ? { mode } : undefined
  fs.writeFileSync(tmp, data, opts)
  try {
    fs.renameSync(tmp, filePath)
  } catch (e) {
    try {
      fs.rmSync(tmp, { force: true })
    } catch {}
    throw e
  }
  if (mode) {
    try {
      fs.chmodSync(filePath, mode)
    } catch {}
  }
  invalidateReadCache(filePath)
  notifyVmWrite(filePath, parsedOrData)
  return true
}

export function atomicWriteJson(filePath, obj, { mode } = {}) {
  const data = typeof obj === 'string' ? obj : JSON.stringify(obj, null, 2)
  return writeAtomicText(filePath, data, obj, { mode })
}

export function writeJsonIfChanged(filePath, obj, { mode } = {}) {
  const data = typeof obj === 'string' ? obj : JSON.stringify(obj, null, 2)
  try {
    if (fs.existsSync(filePath) && readFileCached(filePath) === data) {
      return false
    }
  } catch {}
  return writeAtomicText(filePath, data, obj, { mode })
}

/** Resolve controller/slot binary with `/opt/vm2api` primary and `/opt/kin-gateway` legacy compat fallback. */
export function resolvePackagedBin(
  binName,
  {
    envVars = [],
    projectRoot = '',
    includeRepoRoot = true,
    includeSystemBins = true,
    verifyEnvExists = false,
    fallback = `/opt/vm2api/bin/${binName}`,
  } = {},
) {
  for (const key of envVars) {
    const val = String(process.env[key] || '').trim()
    if (val && (!verifyEnvExists || fs.existsSync(val))) return val
  }
  const candidates = [
    projectRoot ? path.join(projectRoot, 'bin', binName) : '',
    includeRepoRoot ? path.join(REPO_ROOT, 'bin', binName) : '',
    ...(includeSystemBins ? [`/opt/vm2api/bin/${binName}`, `/opt/kin-gateway/bin/${binName}`] : []),
  ].filter(Boolean)
  return candidates.find((candidate) => fs.existsSync(candidate)) || fallback
}

/** Resolve vm2api root preferring explicit arg / KIN_PROJECT_ROOT / `/opt/vm2api` over legacy `/opt/kin-gateway`. */
export function resolveProjectRoot(
  explicit = '',
  { env = process.env, candidates = ['/opt/vm2api', '/opt/kin-gateway'], marker = '' } = {},
) {
  const direct = String(explicit || env?.KIN_PROJECT_ROOT || '').trim()
  if (direct) return direct
  for (const dir of candidates) {
    if (!dir) continue
    // Empty leftovers must not supply an empty live set to maintenance scripts.
    const deployed = marker
      ? fs.statSync(path.join(dir, marker), { throwIfNoEntry: false })?.isFile()
      : fs.statSync(path.join(dir, 'src/server.mjs'), { throwIfNoEntry: false })?.isFile() &&
        ['data', 'vms'].every((name) => fs.statSync(path.join(dir, name), { throwIfNoEntry: false })?.isDirectory())
    if (deployed) return dir
  }
  throw new Error(
    'Cannot confirm vm2api deployment root; refusing to proceed. Check src/server.mjs, data/ and vms/, or specify --root=PATH / KIN_PROJECT_ROOT.',
  )
}
