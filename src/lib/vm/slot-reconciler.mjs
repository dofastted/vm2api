/**
 * Periodic reconciler over the read-only slot inventory (docs/slot-lifecycle.md §8, phase 4).
 *
 * Leader only, every 5 minutes: run the inventory (a child process, see slot-inventory-runner),
 * add the in-process checks the child cannot see (C2), count how many scans in a row each
 * orphan has been seen, log and record an event for new ones, and fix the confirmed ones of
 * the classes an operator switched on. Every class reports only by default.
 *
 * A fix needs all of:
 *   - its class switched on in `settings.slot_lifecycle.reconcile.autofix.<class>`;
 *   - the orphan seen in two scans in a row at least 10 minutes apart (claudify binds a proxy
 *     before it writes the slot, so one scan can catch a slot that is being created);
 *   - the slot still absent when the fix runs (read again, not taken from the report);
 *   - a sane scan: slots were read, and not far fewer than in the previous scan.
 * At most 10 fixes per class per scan; a backlog drains over several scans.
 */
import fs from 'node:fs'
import path from 'node:path'

export const RECONCILE_INTERVAL_MS = 5 * 60_000
const FIRST_TICK_MS = 60_000
export const CONFIRM_SCANS = 2
export const CONFIRM_SPAN_MS = 10 * 60_000
export const FIX_PER_CLASS_PER_SCAN = 10
/** First batch in §10-4. A2, B4, D3, H1 are the second batch; E2 waits for a Rust forget-node call. */
export const AUTOFIX_CLASSES = Object.freeze(['A1', 'C2', 'D1'])
/** Rows `removeVmFromDb` deletes for a slot id; `accounts` and `slot_identities` stay report-only. */
const D1_FIX_TABLES = new Set([
  'vm_pool_members',
  'account_runtime',
  'sticky_sessions',
  'scheduler_node_penalties',
  'scheduler_sticky_bindings',
  'scheduler_pool_members',
])
const SLOT_NODE_TYPES = new Set(['claude_vm', 'codex_vm'])
/** Checks whose new findings get a `reconcile_orphan` event (the rest are listings, not leftovers). */
const EVENT_CHECKS = new Set(['A1', 'A2', 'B1', 'B3', 'C1', 'C2', 'D1', 'D3', 'E1'])
const MAX_EVENTS_PER_SCAN = 50

const isGeminiId = (id) => /^gemini[-:]/.test(String(id || ''))

export function itemKey(it) {
  return [it.check, it.id ?? '', it.table || it.kind || it.host || it.scope || ''].join('|')
}

/** Ids of slots an item points at, for events and fixes. */
function slotIdsOf(it) {
  if (it.check === 'A1') return it.missing_vm_ids || []
  return ['B1', 'B3', 'C1', 'C2', 'D1', 'D3', 'E1'].includes(it.check) && it.id ? [it.id] : []
}

/** Whether the item is of a kind the reconciler can fix (switch aside). */
export function fixableItem(it, { dbRowIds = new Set() } = {}) {
  if (it.check === 'A1') return Boolean(it.missing_vm_ids?.length)
  if (it.check === 'C2') return Boolean(it.id)
  if (it.check === 'D1')
    return (
      D1_FIX_TABLES.has(it.table) &&
      !isGeminiId(it.id) &&
      (!it.node_type || SLOT_NODE_TYPES.has(it.node_type)) &&
      // A `vms` row without a file is E1 (report-only): deleting rows here would take that row too.
      !dbRowIds.has(it.id)
    )
  return false
}

/**
 * Count consecutive sightings. Checks this scan could not run keep their entries as they were.
 * @returns {{ state: object, fresh: object[] }}
 */
export function trackSightings(report, prev = {}, now = Date.now()) {
  const scan = (prev.scan || 0) + 1
  const ran = (check) => {
    const v = String(report.coverage?.[check] ?? 'ok')
    return v === 'ok' || v.startsWith('partial')
  }
  const items = {}
  const fresh = []
  for (const it of report.items || []) {
    const key = itemKey(it)
    const before = prev.items?.[key]
    const inRow = before && before.last_scan === prev.scan
    const s = inRow
      ? { first_seen: before.first_seen, seen_count: before.seen_count + 1, last_scan: scan }
      : { first_seen: now, seen_count: 1, last_scan: scan }
    items[key] = s
    if (!before) fresh.push(it)
    it.seen_count = s.seen_count
    it.first_seen = new Date(s.first_seen).toISOString()
    it.confirmed = s.seen_count >= CONFIRM_SCANS && now - s.first_seen >= CONFIRM_SPAN_MS
  }
  for (const [key, s] of Object.entries(prev.items || {})) {
    if (items[key] || ran(key.split('|')[0])) continue
    if (s.last_scan === prev.scan) items[key] = { ...s, last_scan: scan }
  }
  return { state: { scan, at: now, vms: report.totals?.vms ?? null, items }, fresh }
}

export function createSlotReconciler(deps) {
  const {
    runner,
    stateFile,
    isLeader = () => true,
    getSettings = () => ({}),
    getVm,
    listVmIds,
    watchdog = null,
    unbindProxy,
    removeVmRows,
    syncScheduler = async () => {},
    recordEvent = null,
    now = () => Date.now(),
    log = console,
  } = deps
  let timer = null
  let inflight = null
  let stopped = true
  let lastTick = null

  const readState = () => {
    try {
      return JSON.parse(fs.readFileSync(stateFile, 'utf8'))
    } catch {
      return {}
    }
  }
  const writeState = (s) => {
    fs.mkdirSync(path.dirname(stateFile), { recursive: true, mode: 0o700 })
    fs.writeFileSync(`${stateFile}.tmp`, JSON.stringify(s), { mode: 0o600 })
    fs.renameSync(`${stateFile}.tmp`, stateFile)
  }
  const settings = () => {
    const r = getSettings()?.reconcile
    return { enabled: r?.enabled !== false, autofix: r?.autofix && typeof r.autofix === 'object' ? r.autofix : {} }
  }
  const slotGone = (id) => !getVm(id)

  /** C2: watchdog state for slots that no longer exist (in-process, the inventory child cannot see it). */
  function addInProcessChecks(report) {
    if (typeof watchdog?.trackedIds !== 'function') return
    const live = new Set(listVmIds())
    for (const id of watchdog.trackedIds()) if (!live.has(id)) report.items.push({ check: 'C2', id })
    report.coverage = { ...report.coverage, C2: 'ok' }
    if (report.not_covered) {
      const { C2: _covered, ...rest } = report.not_covered
      report.not_covered = rest
    }
    report.summary = {}
    for (const it of report.items) report.summary[it.check] = (report.summary[it.check] || 0) + 1
  }

  /** Why fixes are off for the whole scan, or null. */
  function scanUnsafe(report, prev) {
    const vms = report.totals?.vms
    if (!Number.isFinite(vms) || vms <= 0) return 'no_slots_read'
    if (Number.isFinite(prev.vms) && vms < prev.vms * 0.8) return 'slot_count_dropped'
    return null
  }

  async function fix(report, autofix) {
    const dbRowIds = new Set(
      report.items.filter((it) => it.check === 'E1' && it.kind === 'db_row_without_file').map((it) => it.id),
    )
    const done = { A1: 0, C2: 0, D1: 0 }
    const removedRows = new Set()
    for (const it of report.items) {
      it.fixable = fixableItem(it, { dbRowIds })
      if (!it.fixable || autofix[it.check] !== true || !it.confirmed) continue
      if (done[it.check] >= FIX_PER_CLASS_PER_SCAN) {
        it.fix_deferred = 'per_scan_limit'
        continue
      }
      try {
        if (it.check === 'A1') {
          const ids = it.missing_vm_ids.filter(slotGone)
          for (const vmId of ids) unbindProxy(it.id, vmId)
          it.fixed = ids.length ? { unbound_vm_ids: ids } : false
        } else if (it.check === 'C2') {
          if (!slotGone(it.id)) continue
          watchdog.forget(it.id)
          it.fixed = true
        } else if (it.check === 'D1') {
          if (removedRows.has(it.id)) {
            it.fixed = true
            continue
          }
          if (!slotGone(it.id)) continue
          const r = await removeVmRows(it.id)
          if (!r?.ok) throw new Error(r?.error || 'row delete failed')
          removedRows.add(it.id)
          it.fixed = true
        }
        if (it.fixed) {
          done[it.check]++
          log.info?.(`[slot-reconcile] fixed ${it.check} ${it.id} ${JSON.stringify(it.fixed)}`)
        }
      } catch (e) {
        it.fix_error = String(e?.message || e).slice(0, 200)
        log.warn?.(`[slot-reconcile] fix ${it.check} ${it.id} failed: ${it.fix_error}`)
      }
    }
    if (removedRows.size) await syncScheduler('slot_reconcile_d1')
    return done
  }

  function announce(fresh) {
    let events = 0
    for (const it of fresh) {
      if (!EVENT_CHECKS.has(it.check)) continue
      log.warn?.(`[slot-reconcile] new orphan ${it.check} ${it.id ?? '-'} ${it.table || it.kind || ''}`.trim())
      for (const slotId of slotIdsOf(it)) {
        if (!recordEvent || events >= MAX_EVENTS_PER_SCAN) break
        events++
        recordEvent({
          slotId,
          provider: isGeminiId(slotId) ? 'gemini' : it.provider || null,
          eventType: 'reconcile_orphan',
          reason: it.check,
          actor: 'system',
          meta: { check: it.check, item_id: it.id ?? null, table: it.table || null, kind: it.kind || null },
        })
      }
    }
  }

  async function reconcileOnce({ manual = false } = {}) {
    const startedAt = now()
    await runner.start()
    if (runner.lastError) {
      lastTick = { at: new Date(startedAt).toISOString(), error: runner.lastError.message }
      return lastTick
    }
    const report = runner.readLast()
    if (!report) return null
    // A standby (or a process after handover) only refreshes the read-only report.
    if (!isLeader()) return report
    addInProcessChecks(report)
    const prev = readState()
    const { state, fresh } = trackSightings(report, prev, startedAt)
    const { autofix } = settings()
    const unsafe = scanUnsafe(report, prev)
    const fixed = unsafe ? null : await fix(report, autofix)
    if (unsafe) for (const it of report.items) it.fixable = fixableItem(it)
    announce(fresh)
    report.reconcile = {
      at: new Date(startedAt).toISOString(),
      duration_ms: now() - startedAt,
      manual,
      autofix: Object.fromEntries(AUTOFIX_CLASSES.map((c) => [c, autofix[c] === true])),
      fixes_skipped: unsafe,
      fixed,
      new_orphans: fresh.length,
    }
    writeState(state)
    runner.save(report)
    lastTick = { at: report.reconcile.at, fixed, new_orphans: fresh.length }
    return report
  }

  function runNow(opts) {
    inflight ||= reconcileOnce(opts)
      .catch((e) => {
        lastTick = { at: new Date(now()).toISOString(), error: String(e?.message || e) }
        log.warn?.(`[slot-reconcile] ${lastTick.error}`)
      })
      .finally(() => {
        inflight = null
      })
    return inflight
  }

  function tick() {
    if (stopped || !isLeader() || !settings().enabled) return
    void runNow()
  }

  return {
    runner,
    runNow: (opts = {}) => runNow({ manual: true, ...opts }),
    tick,
    start() {
      if (!stopped) return
      stopped = false
      timer = setTimeout(function next() {
        tick()
        timer = setTimeout(next, RECONCILE_INTERVAL_MS)
        timer.unref?.()
      }, FIRST_TICK_MS)
      timer.unref?.()
    },
    stop() {
      stopped = true
      clearTimeout(timer)
      timer = null
    },
    get running() {
      return Boolean(inflight) || runner.running
    },
    get lastTick() {
      return lastTick
    },
  }
}
