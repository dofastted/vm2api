/**
 * Slot retirement archive: one credential package + one redacted record per retired slot.
 *
 *   <root>/<YYYYMMDD>/<id>-<retiredAtMs>/
 *     credential.pkg.json  exportVmPackage() output, the same content the panel export produces
 *     record.json          the slot record without tokens or proxy passwords, plus retire progress
 *
 * Files are 0600 in a 0700 directory, like the rest of the data directory. The package file is read
 * back and compared by sha256 before the pipeline may destroy anything. Whatever the slot still has is
 * archived; what a restore would need but the slot no longer has (a dead slot's cleared tokens, a
 * fingerprint never generated) is listed in `missing` instead of blocking the retirement.
 */
import crypto from 'node:crypto'
import fs from 'node:fs'
import path from 'node:path'

export const ARCHIVE_FORMAT = 'vm2api-slot-archive-v1'
export const CREDENTIAL_FILE = 'credential.pkg.json'
const DAY_MS = 86_400_000
const RETAIN_DAYS = 180
export const ARCHIVE_MAX_BYTES = 2 * 1024 * 1024 * 1024

const sha256 = (buf) => crypto.createHash('sha256').update(buf).digest('hex')

/** Strip secrets from the slot record kept next to the package. */
export function redactSlotRecord(vm) {
  const SECRET_KEY =
    /(^|_)(token|access_token|refresh_token|id_token|password|secret|api_key|apikey|cookie|session_key)$/i
  const walk = (value, depth) => {
    if (depth > 12) return '[depth]'
    if (Array.isArray(value)) return value.map((v) => walk(v, depth + 1))
    if (!value || typeof value !== 'object') return value
    const out = {}
    for (const [k, v] of Object.entries(value)) {
      if (SECRET_KEY.test(k)) out[k] = v == null || v === '' ? v : '[redacted]'
      else if (k === 'url' && typeof v === 'string' && /:\/\/[^/]*@/.test(v))
        out[k] = v.replace(/:\/\/[^/@]*@/, '://[redacted]@')
      else out[k] = walk(v, depth + 1)
    }
    return out
  }
  return walk(vm, 0)
}

/**
 * What a restore would need that the package does not carry. `expect` says what the slot had on disk
 * (a credential file, a fingerprint directory); an absent item is reported, never fatal.
 */
export function packageGaps(pkg, { credential = false, fingerprint = false } = {}) {
  if (!pkg || typeof pkg !== 'object' || pkg.type !== 'vm2api-vm-package' || !pkg.vm) return ['package']
  const cred = pkg.credential
  // buildVmPackage: { platform: 'anthropic', export } or { platform: 'openai', accounts: [...] }.
  const hasCred =
    (cred?.platform === 'anthropic' && cred.export && typeof cred.export === 'object') ||
    (cred?.platform === 'openai' && Array.isArray(cred.accounts) && cred.accounts.length > 0)
  return [
    ...(credential && !hasCred ? ['credential'] : []),
    // vms/<id>/kvm/fingerprint is exported as environment.computer_files (collectSlotComputerFiles).
    ...(fingerprint && !Object.keys(pkg.environment?.computer_files || {}).length ? ['fingerprint'] : []),
  ]
}

function writeFile0600(file, buf) {
  const tmp = `${file}.tmp-${process.pid}`
  fs.writeFileSync(tmp, buf, { mode: 0o600 })
  fs.renameSync(tmp, file)
}

/**
 * Write and verify one slot's archive. Idempotent per (id, retiredAt): a rerun rewrites the same dir.
 * Returns { ok, dir, sha256, bytes, missing } or { ok:false, code, error } (nothing may be destroyed then).
 */
export function writeSlotArchive({ root, vm, pkg, retiredAt, record = {}, expect = {} }) {
  try {
    const body = Buffer.from(JSON.stringify(pkg))
    const at = new Date(retiredAt)
    const dir = path.join(root, at.toISOString().slice(0, 10).replace(/-/g, ''), `${vm.id}-${at.getTime()}`)
    fs.mkdirSync(dir, { recursive: true, mode: 0o700 })
    try {
      fs.chmodSync(root, 0o700)
    } catch {}
    const file = path.join(dir, CREDENTIAL_FILE)
    writeFile0600(file, body)
    const back = fs.readFileSync(file)
    if (sha256(back) !== sha256(body)) {
      return { ok: false, code: 'archive_readback_mismatch', error: 'package read back differs from what was written' }
    }
    // Judge what was stored, not the object in memory.
    const missing = packageGaps(JSON.parse(back.toString('utf8')), expect)
    const meta = {
      format: ARCHIVE_FORMAT,
      slot_id: vm.id,
      retired_at: at.toISOString(),
      sha256: sha256(body),
      bytes: body.length,
      missing,
    }
    writeFile0600(
      path.join(dir, 'record.json'),
      Buffer.from(JSON.stringify({ ...meta, ...record, vm: redactSlotRecord(vm) }, null, 2)),
    )
    return { ok: true, dir, ...meta }
  } catch (error) {
    return { ok: false, code: error?.code || 'archive_write_failed', error: error?.message || String(error) }
  }
}

/** Merge fields into an existing record.json (final state after the pipeline finishes or is cancelled). */
export function updateSlotArchiveRecord(dir, patch) {
  const file = path.join(dir, 'record.json')
  const cur = JSON.parse(fs.readFileSync(file, 'utf8'))
  writeFile0600(file, Buffer.from(JSON.stringify({ ...cur, ...patch }, null, 2)))
}

function dirBytes(dir) {
  let total = 0
  for (const ent of fs.readdirSync(dir, { withFileTypes: true })) {
    const p = path.join(dir, ent.name)
    total += ent.isDirectory() ? dirBytes(p) : ent.isFile() ? fs.statSync(p).size : 0
  }
  return total
}

/** Every archive directory, oldest first: `{ dir, at, slot_id }`. */
export function listSlotArchives(root) {
  const entries = []
  if (!root || !fs.existsSync(root)) return entries
  for (const day of fs.readdirSync(root).sort()) {
    const dayDir = path.join(root, day)
    if (!/^\d{8}$/.test(day) || !fs.statSync(dayDir).isDirectory()) continue
    for (const name of fs.readdirSync(dayDir).sort()) {
      const m = /^(.+)-(\d{13})$/.exec(name)
      if (m && fs.statSync(path.join(dayDir, name)).isDirectory())
        entries.push({ dir: path.join(dayDir, name), at: Number(m[2]), slot_id: m[1] })
    }
  }
  return entries.sort((a, b) => a.at - b.at)
}

/** Where retired slots are archived, under the data directory. */
export function slotArchiveRoot(dataDir) {
  return path.join(dataDir, 'archive', 'slots')
}

/** Every archive with its record (null when unreadable); oldest first unless `newestFirst`. */
export function listSlotArchiveRecords(root, { newestFirst = false, limit = Infinity } = {}) {
  const entries = listSlotArchives(root)
  if (newestFirst) entries.reverse()
  return entries.slice(0, limit).map((a) => ({ ...a, record: readSlotArchiveRecord(a.dir) }))
}

export function readSlotArchiveRecord(dir) {
  try {
    return JSON.parse(fs.readFileSync(path.join(dir, 'record.json'), 'utf8'))
  } catch {
    return null
  }
}

/** Size and age of the archive, for the reconciler's H1 check. */
export function slotArchiveUsage({ root, now = Date.now(), maxBytes = ARCHIVE_MAX_BYTES }) {
  const entries = listSlotArchives(root)
  return {
    archives: entries.length,
    bytes: entries.reduce((n, e) => n + dirBytes(e.dir), 0),
    max_bytes: maxBytes,
    expired: entries.filter((e) => now - e.at > RETAIN_DAYS * DAY_MS).length,
    oldest: entries[0] ? new Date(entries[0].at).toISOString() : null,
  }
}

/**
 * Retention: a whole archive (package and record together) after 180 days, then oldest first while
 * the total is above `maxBytes`. Returns what was removed.
 */
export function pruneSlotArchives({ root, now = Date.now(), maxBytes = ARCHIVE_MAX_BYTES }) {
  const removed = []
  if (!fs.existsSync(root)) return { ok: true, removed, bytes: 0 }
  const entries = listSlotArchives(root)
  const rm = (file, why) => {
    if (!fs.existsSync(file)) return
    removed.push({ path: file, why })
    fs.rmSync(file, { recursive: true, force: true })
  }
  for (const e of entries) if (now - e.at > RETAIN_DAYS * DAY_MS) rm(e.dir, 'retention')
  const live = entries.filter((e) => fs.existsSync(e.dir))
  const sizes = live.map((e) => dirBytes(e.dir))
  let bytes = sizes.reduce((a, b) => a + b, 0)
  for (let i = 0; i < live.length && bytes > maxBytes; i++) {
    rm(live[i].dir, 'max_bytes')
    bytes -= sizes[i]
  }
  return { ok: true, removed, bytes }
}
