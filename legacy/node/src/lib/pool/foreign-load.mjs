/**
 * Blue/green overlap: the draining controller's live load, as seen by the new leader.
 *
 * In-process scheduling counters (per-account/per-family/per-VM inflight, quota inflight, managed-key
 * inflight) are in memory only. Without this the new leader would see every slot idle while the old
 * controller still streams on it, and hand out up to twice the configured concurrency.
 *
 * The draining controller writes exportLiveLoad() to a small JSON file as its requests finish; the
 * leader folds the difference into its own counters (createForeignLoad().apply) and takes it out
 * again when the old controller exits (clear).
 */
import fs from 'node:fs'
import path from 'node:path'

const count = (n) => (Number.isFinite(Number(n)) && Number(n) > 0 ? Math.floor(Number(n)) : 0)

function mapToObject(map) {
  const out = {}
  for (const [k, v] of map || []) if (count(v)) out[k] = count(v)
  return out
}

export function exportLiveLoad({ scheduler, accountQuota, apiKeys } = {}) {
  const families = {}
  for (const [accountId, byFamily] of scheduler?.inflightFamily || []) {
    const row = mapToObject(byFamily)
    if (Object.keys(row).length) families[accountId] = row
  }
  const vmsSource =
    typeof scheduler?.liveVmInflightMap === 'function' ? scheduler.liveVmInflightMap() : scheduler?.vmInflight
  return {
    accounts: mapToObject(scheduler?.inflight),
    families,
    vms: mapToObject(vmsSource),
    quota: mapToObject(accountQuota?.inflight),
    keys: mapToObject(apiKeys?.inflight),
    seats: [],
  }
}

function adjust(map, key, delta) {
  if (!map || !delta) return
  const next = Math.max(0, (map.get(key) || 0) + delta)
  if (next === 0) map.delete(key)
  else map.set(key, next)
}

function diffInto(map, prev = {}, next = {}, touched) {
  for (const key of new Set([...Object.keys(prev), ...Object.keys(next)])) {
    const delta = count(next[key]) - count(prev[key])
    if (!delta) continue
    adjust(map, key, delta)
    touched?.add(key)
  }
}

const EMPTY = Object.freeze({ accounts: {}, families: {}, vms: {}, quota: {}, keys: {}, seats: [] })

export function createForeignLoad({ scheduler, accountQuota, apiKeys, logger = console } = {}) {
  let applied = EMPTY

  function apply(snapshot) {
    const next = snapshot && typeof snapshot === 'object' ? { ...EMPTY, ...snapshot } : EMPTY
    const accounts = new Set()
    const vms = new Set()
    diffInto(scheduler?.inflight, applied.accounts, next.accounts, accounts)
    diffInto(scheduler?.vmInflight, applied.vms, next.vms, vms)
    diffInto(accountQuota?.inflight, applied.quota, next.quota)
    // Managed-key and per-user concurrency (ApiKeyStore.canAccept) count from this map.
    diffInto(apiKeys?.inflight, applied.keys, next.keys)
    for (const accountId of new Set([...Object.keys(applied.families || {}), ...Object.keys(next.families || {})])) {
      let byFamily = scheduler?.inflightFamily?.get(accountId)
      if (!byFamily && scheduler?.inflightFamily) {
        byFamily = new Map()
        scheduler.inflightFamily.set(accountId, byFamily)
      }
      diffInto(byFamily, applied.families?.[accountId], next.families?.[accountId])
      if (byFamily && byFamily.size === 0) scheduler.inflightFamily.delete(accountId)
      accounts.add(accountId)
    }
    applied = next
    for (const accountId of accounts) scheduler?.notifyCapacity?.(accountId)
    if (vms.size || accounts.size) scheduler?.signalChange?.()
  }

  return {
    apply,
    clear: () => apply(EMPTY),
    snapshot: () => applied,
    ghostSeatCount: () => 0,
    logger,
  }
}

export function foreignLoadPath(dataDir) {
  return path.join(dataDir, 'run', 'handover-load.json')
}

/** Draining side: rewrite the file when the load changes, and as a heartbeat. */
export function startLoadWriter({ file, read, intervalMs = 1000, heartbeatMs = 5000 } = {}) {
  let last = ''
  let lastWrite = 0
  const write = () => {
    const body = JSON.stringify(read())
    const now = Date.now()
    if (body === last && now - lastWrite < heartbeatMs) return
    fs.mkdirSync(path.dirname(file), { recursive: true })
    const tmp = `${file}.${process.pid}.tmp`
    fs.writeFileSync(tmp, JSON.stringify({ at: now, load: JSON.parse(body) }))
    fs.renameSync(tmp, file)
    last = body
    lastWrite = now
  }
  const tick = () => {
    try {
      write()
    } catch {}
  }
  tick()
  const timer = setInterval(tick, intervalMs)
  timer.unref?.()
  return {
    stop({ remove = true } = {}) {
      clearInterval(timer)
      if (remove) fs.rmSync(file, { force: true })
    },
  }
}

/**
 * Leader side: fold the peer's file in. A missing file counts as no load (a clean exit removes it
 * after the drain). A file that stops being refreshed keeps its last snapshot: the peer may still be
 * streaming with a stalled writer, and dropping its load would let this leader over-admit. The
 * fresh→stale and stale→fresh transitions are logged so an over-admission can be traced afterwards.
 *
 * onGone fires once when the peer has evidently exited, so the overlap ends even if the deploy script
 * never sends SIGHUP: the file was removed, it has not been refreshed for goneMs (crash, kill), or it
 * never appeared within goneMs of activation. The exclusive pass then clears the foreign load.
 */
export function startLoadReader({
  file,
  foreign,
  intervalMs = 1000,
  staleMs = 15000,
  goneMs = 60000,
  onGone = null,
  logger = console,
} = {}) {
  const started = Date.now()
  let seen = false
  let lastFresh = 0
  let stale = false
  let gone = false
  const log = (event, extra = {}) => {
    try {
      logger.log(JSON.stringify({ event, ...extra }))
    } catch {}
  }
  const tick = () => {
    const now = Date.now()
    let missing = false
    let doc = null
    try {
      doc = JSON.parse(fs.readFileSync(file, 'utf8'))
    } catch (e) {
      missing = e?.code === 'ENOENT'
    }
    if (doc && now - Number(doc.at) <= staleMs) {
      if (stale) log('handover-load-fresh', { stale_ms: now - lastFresh })
      stale = false
      seen = true
      lastFresh = now
      foreign.apply(doc.load)
    } else if (missing) {
      foreign.apply(null)
    } else if (seen && !stale) {
      // Keep the last snapshot until the peer is gone.
      stale = true
      log('handover-load-stale', { age_ms: doc ? now - Number(doc.at) : null, kept: true })
    }
    if (gone || !onGone) return
    const peerGone = seen ? missing || now - lastFresh > goneMs : now - started > goneMs
    if (!peerGone) return
    gone = true
    try {
      onGone()
    } catch {}
  }
  tick()
  const timer = setInterval(tick, intervalMs)
  timer.unref?.()
  return {
    stop() {
      clearInterval(timer)
      foreign.clear()
    },
  }
}
