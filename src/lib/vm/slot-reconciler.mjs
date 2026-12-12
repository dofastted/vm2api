/**
 * Periodic reconciler over the read-only slot inventory (docs/slot-lifecycle-design.zh.md §5, phase 4).
 *
 * Leader only, every 5 minutes: run the inventory (a child process, see slot-inventory-runner),
 * add the in-process checks the child cannot see (B4, C2, H1), count how many scans in a row each
 * orphan has been seen, log and record an event for new ones, and fix the confirmed ones of
 * the classes an operator switched on. Every class reports only by default.
 *
 * A fix needs all of:
 *   - its class switched on in `settings.slot_lifecycle.reconcile.autofix.<class>`;
 *   - the orphan seen in two scans in a row at least 10 minutes apart (a provisioning integration binds a proxy
 *     before it writes the slot, so one scan can catch a slot that is being created);
 *   - the slot (or proxy) still in the orphan state when the fix runs (read again, not taken
 *     from the report);
 *   - a sane scan: slots were read, and not far fewer than in the previous scan.
 * Limits by risk (§5.3): classes that only touch this host's files or in-process state (A2, A2_full, C2, H1)
 * fix up to 100 per scan and 1000 an hour; classes that touch exits, DB rows or remote slots (A1, B4, D1,
 * D3) 10 per scan and 60 an hour. While a switched-on class still has confirmed items held back by the
 * per-scan limit, the next scan starts at once (a backlog drains in minutes, not hours); every round reads
 * the inventory again and checks each item again, so a quick round never confirms anything sooner.
 */
import fs from 'node:fs'
import path from 'node:path'
import { createLeaderLoop } from './leader-loop.mjs'
import { atomicWriteJson } from './vm-file.mjs'

export const RECONCILE_INTERVAL_MS = 5 * 60_000
const FIRST_TICK_MS = 60_000
export const CONFIRM_SCANS = 2
export const CONFIRM_SPAN_MS = 10 * 60_000
export const FIX_PER_CLASS_PER_SCAN = 10
const LOW_RISK = new Set(['A2', 'A2_full', 'C2', 'H1'])
export const fixLimitPerScan = (c) => (LOW_RISK.has(c) ? 100 : FIX_PER_CLASS_PER_SCAN)
export const fixLimitPerHour = (c) => (LOW_RISK.has(c) ? 1000 : 60)
/** Rounds in one drain (periodic or operator); each round is a full scan. */
export const DRAIN_MAX_ROUNDS = 30
const HOUR_MS = 60 * 60_000
/**
 * §10-4: first batch A1, C2, D1; second batch A2 (+ A2_full, the residue of deleted proxies), B4, D3, H1.
 * E2 (Rust nodes without a slot) needs a forget-node call in the Rust scheduler and stays report-only.
 */
export const AUTOFIX_CLASSES = Object.freeze(['A1', 'A2', 'A2_full', 'B4', 'C2', 'D1', 'D3', 'H1'])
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
const EVENT_CHECKS = new Set(['A1', 'A2', 'B1', 'B3', 'B4', 'C1', 'C2', 'D1', 'D3', 'E1'])
const MAX_EVENTS_PER_SCAN = 50

const isGeminiId = (id) => /^gemini[-:]/.test(String(id || ''))

export function itemKey(it) {
  // A1 is counted per slot id: a slot that is being created (proxy bound before vm.json is written)
  // must not inherit the confirmation of an older orphan binding on the same proxy.
  if (it.check === 'A1') return ['A1', it.id ?? '', it.vm_id ?? ''].join('|')
  return [it.check, it.id ?? '', it.table || it.kind || it.host || it.scope || ''].join('|')
}

/** One A1 item per (proxy, missing slot id), so each binding is confirmed and fixed on its own. */
export function splitA1(items = []) {
  return items.flatMap((it) =>
    it.check === 'A1' && !it.vm_id && Array.isArray(it.missing_vm_ids)
      ? it.missing_vm_ids.map((vmId) => ({ ...it, vm_id: vmId, missing_vm_ids: [vmId] }))
      : [it],
  )
}

/** Ids of slots an item points at, for events and fixes. */
function slotIdsOf(it) {
  if (it.check === 'A1') return it.vm_id ? [it.vm_id] : it.missing_vm_ids || []
  return ['B1', 'B3', 'B4', 'C1', 'C2', 'D1', 'D3', 'E1'].includes(it.check) && it.id ? [it.id] : []
}

/** Whether the item is of a kind the reconciler can fix (switch aside). */
export function fixableItem(it, { dbRowIds = new Set() } = {}) {
  if (it.check === 'A1') return Boolean(it.vm_id || it.missing_vm_ids?.length)
  // Only exits this host runs; a node's egress is its own.
  if (it.check === 'A2') return Boolean(it.id) && it.host === 'local'
  if (it.check === 'A2_full') return Boolean(it.id && it.kind)
  if (it.check === 'B4' || it.check === 'C2' || it.check === 'H1') return Boolean(it.id)
  // Supplier tags and Gemini prefs stay: the supplier side owns them.
  if (it.check === 'D3') return Boolean(it.id) && (it.kind === 'test_schedule' || /^active_vm:/.test(it.kind || ''))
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
    /** The account a missing slot belonged to ({ provider, email, account_uuid } or null), from the tables kept after it. */
    accountOfSlot = async () => null,
    /** Reserve the exit for that account before the binding goes (§10-8: an exit is never handed out again). */
    markRetired = null,
    flushProxies = async () => ({ ok: true }),
    removeVmRows,
    proxyBoundIds = () => [],
    stopEgress = null,
    cleanEgressResidue = null,
    listDeferredRemote = () => [],
    destroyDeferredRemote = null,
    archiveUsage = () => null,
    pruneArchives = null,
    clearTestSchedule = null,
    clearActiveVm = null,
    syncScheduler = async () => {},
    recordEvent = null,
    /** The lifecycle breaker (§10-11): while it is tripped nothing is fixed, only reported. */
    paused = () => false,
    now = () => Date.now(),
    log = console,
  } = deps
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
    atomicWriteJson(stateFile, s, { mode: 0o600 })
  }
  const settings = () => {
    const r = getSettings()?.reconcile
    return { enabled: r?.enabled !== false, autofix: r?.autofix && typeof r.autofix === 'object' ? r.autofix : {} }
  }
  // getVm takes the slot id only; a (projectRoot, id) registry function would read vms/undefined.json.
  if (typeof getVm !== 'function' || getVm.length > 1)
    throw new TypeError('createSlotReconciler: getVm must be (id) => vm')
  const slotGone = (id) => !getVm(id)

  /**
   * What only this process can see: B4 (slots retired with force whose node kept its copy), C2
   * (watchdog state of slots that are gone), H1 (archive above its cap).
   */
  function addInProcessChecks(report) {
    const cover = {}
    if (typeof watchdog?.trackedIds === 'function') {
      const live = new Set(listVmIds())
      for (const id of watchdog.trackedIds()) if (!live.has(id)) report.items.push({ check: 'C2', id })
      cover.C2 = 'ok'
    }
    for (const d of listDeferredRemote() || [])
      report.items.push({ check: 'B4', id: d.id, node_id: d.node_id, archive_dir: d.dir, since: d.at || null })
    cover.B4 = 'ok'
    const usage = archiveUsage()
    if (usage) {
      cover.H1 = 'ok'
      if (usage.bytes > usage.max_bytes || usage.expired > 0)
        report.items.push({ check: 'H1', id: 'archive', ...usage })
    }
    report.coverage = { ...report.coverage, ...cover }
    if (report.not_covered) {
      const rest = { ...report.not_covered }
      for (const k of Object.keys(cover)) delete rest[k]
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

  /** One fix per class: returns what was done (truthy) or false when the orphan is gone or came back. */
  const fixers = {
    A1: async (it) => {
      const vmId = it.vm_id || it.missing_vm_ids?.[0]
      if (!vmId || !slotGone(vmId)) return false
      // The slot left without the retire pipeline: keep its exit for its account, as a retirement would.
      const account = await accountOfSlot(vmId)
      let reserved = false
      if (account?.email || account?.account_uuid) {
        if (typeof markRetired !== 'function') throw new Error('markRetired not wired')
        const r = markRetired(it.id, {
          provider: account.provider || null,
          email: account.email ? String(account.email).toLowerCase() : null,
          account_uuid: account.account_uuid || null,
          slot_id: vmId,
          at: new Date(now()).toISOString(),
        })
        if (r && r.ok === false) throw new Error(r.error || 'mark retired failed')
        reserved = true
      }
      unbindProxy(it.id, vmId)
      const flushed = await flushProxies()
      if (flushed && flushed.ok === false) throw new Error(flushed.error || 'proxy pool not persisted')
      return { unbound_vm_id: vmId, reserved }
    },
    A2: async (it) => {
      const bound = proxyBoundIds(it.id)
      if (bound && bound.length) return false
      stopEgress(it.id)
      return true
    },
    B4: async (it) => {
      const r = await destroyDeferredRemote(it)
      if (r?.ok) return r.result || true
      if (r?.code === 'node_unreachable') return false
      throw new Error(r?.error || r?.code || 'remote destroy failed')
    },
    C2: async (it) => {
      if (!slotGone(it.id)) return false
      watchdog.forget(it.id)
      return true
    },
    D1: async (it, ctx) => {
      if (ctx.removedRows.has(it.id)) return true
      if (!slotGone(it.id)) return false
      const r = await removeVmRows(it.id)
      if (!r?.ok) throw new Error(r?.error || 'row delete failed')
      ctx.removedRows.add(it.id)
      return true
    },
    D3: async (it) => {
      if (!slotGone(it.id)) return false
      if (it.kind === 'test_schedule') clearTestSchedule(it.id)
      // clearActiveVm checks the pointer still names this slot and returns false when it moved on.
      else return clearActiveVm(it.kind.slice('active_vm:'.length), it.id) !== false
      return true
    },
    H1: async () => pruneArchives(),
  }
  const wired = {
    A2: () => typeof stopEgress === 'function',
    A2_full: () => typeof cleanEgressResidue === 'function',
    B4: () => typeof destroyDeferredRemote === 'function',
    C2: () => typeof watchdog?.forget === 'function',
    D3: () => typeof clearTestSchedule === 'function' && typeof clearActiveVm === 'function',
    H1: () => typeof pruneArchives === 'function',
  }

  async function fix(report, autofix, fixedThisHour = {}) {
    const dbRowIds = new Set(
      report.items.filter((it) => it.check === 'E1' && it.kind === 'db_row_without_file').map((it) => it.id),
    )
    const done = Object.fromEntries(AUTOFIX_CLASSES.map((c) => [c, 0]))
    const ctx = { removedRows: new Set() }
    const residue = []
    for (const it of report.items) {
      it.fixable = fixableItem(it, { dbRowIds }) && (wired[it.check]?.() ?? true)
      if (!it.fixable || autofix[it.check] !== true || !it.confirmed || paused()) continue
      // A blue/green handover mid-scan: the new leader owns the fixes from here.
      if (!isLeader()) {
        it.fix_deferred = 'not_leader'
        continue
      }
      // D1 counts slots, not rows: one delete takes every row of the slot.
      const used =
        it.check === 'D1' ? ctx.removedRows.size : done[it.check] + (it.check === 'A2_full' ? residue.length : 0)
      const hourLeft = fixLimitPerHour(it.check) - (fixedThisHour[it.check] || 0)
      if (used >= Math.min(fixLimitPerScan(it.check), hourLeft) && !(it.check === 'D1' && ctx.removedRows.has(it.id))) {
        it.fix_deferred = used >= hourLeft ? 'hourly_limit' : 'per_scan_limit'
        continue
      }
      // The residue of deleted proxies is cleared in one pass against a fresh scan, below.
      if (it.check === 'A2_full') {
        residue.push(it)
        continue
      }
      try {
        it.fixed = await fixers[it.check](it, ctx)
        if (it.fixed) {
          done[it.check] = it.check === 'D1' ? ctx.removedRows.size : done[it.check] + 1
          log.info?.(`[slot-reconcile] fixed ${it.check} ${it.id} ${JSON.stringify(it.fixed)}`)
        }
      } catch (e) {
        it.fix_error = String(e?.message || e).slice(0, 200)
        log.warn?.(`[slot-reconcile] fix ${it.check} ${it.id} failed: ${it.fix_error}`)
      }
    }
    if (residue.length) {
      try {
        const r = await cleanEgressResidue(residue.map((it) => ({ kind: it.kind, name: it.id })))
        const ok = new Set((r?.done || []).map((d) => `${d.kind}|${d.name}`))
        const failed = new Map((r?.failed || []).map((f) => [`${f.kind}|${f.name}`, f.errors?.join('; ') || 'failed']))
        for (const it of residue) {
          const k = `${it.kind}|${it.id}`
          if (ok.has(k)) {
            it.fixed = true
            done.A2_full++
          } else if (failed.has(k)) it.fix_error = String(failed.get(k)).slice(0, 200)
          else it.fixed = false // no longer residue in the fresh scan
        }
        if (done.A2_full) log.info?.(`[slot-reconcile] cleared ${done.A2_full} egress residue item(s)`)
      } catch (e) {
        for (const it of residue) it.fix_error = String(e?.message || e).slice(0, 200)
      }
    }
    if (ctx.removedRows.size) await syncScheduler('slot_reconcile_d1')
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

  /** `classes`: an operator's one-shot fix of those classes (still confirmed items only, still the limits). */
  async function reconcileOnce({ manual = false, classes = null } = {}) {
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
    report.items = splitA1(report.items || [])
    addInProcessChecks(report)
    const prev = readState()
    const { state, fresh } = trackSightings(report, prev, startedAt)
    const autofix = Array.isArray(classes)
      ? Object.fromEntries(classes.filter((c) => AUTOFIX_CLASSES.includes(c)).map((c) => [c, true]))
      : settings().autofix
    const unsafe = scanUnsafe(report, prev)
    const fixLog = (prev.fix_log || []).filter((e) => startedAt - e.at < HOUR_MS)
    const fixedThisHour = {}
    for (const e of fixLog)
      for (const [c, n] of Object.entries(e.fixed || {})) fixedThisHour[c] = (fixedThisHour[c] || 0) + n
    const fixed = unsafe ? null : await fix(report, autofix, fixedThisHour)
    const fixedSome = Object.fromEntries(Object.entries(fixed || {}).filter(([, n]) => n > 0))
    state.fix_log = Object.keys(fixedSome).length ? [...fixLog, { at: startedAt, fixed: fixedSome }] : fixLog
    if (unsafe) for (const it of report.items) it.fixable = fixableItem(it) && (wired[it.check]?.() ?? true)
    announce(fresh)
    report.reconcile = {
      at: new Date(startedAt).toISOString(),
      duration_ms: now() - startedAt,
      manual,
      ...(classes ? { operator_fix: Object.keys(autofix) } : {}),
      autofix: Object.fromEntries(AUTOFIX_CLASSES.map((c) => [c, autofix[c] === true])),
      fixes_skipped: unsafe,
      fixed,
      new_orphans: fresh.length,
    }
    // After a handover the new leader keeps the counts: a scan that lost leadership writes nothing.
    if (!isLeader()) return report
    writeState(state)
    runner.save(report)
    lastTick = { at: report.reconcile.at, fixed, new_orphans: fresh.length }
    return report
  }

  /** Classes still holding confirmed items back only because of the per-scan limit. */
  const backlog = (report) =>
    report?.items
      ? [...new Set(report.items.filter((it) => it.fix_deferred === 'per_scan_limit').map((it) => it.check))]
      : []

  /**
   * One scan, then more at once while a fixed class still has a held-back backlog (and the last round
   * fixed something, leadership holds, the breaker is closed). The report keeps the totals of the drain.
   */
  async function drain(opts = {}) {
    const total = {}
    let report = null
    let rounds = 0
    while (rounds < DRAIN_MAX_ROUNDS) {
      report = await reconcileOnce(opts)
      rounds++
      const fixed = report?.reconcile?.fixed
      if (!fixed) break
      let any = false
      for (const [c, n] of Object.entries(fixed)) {
        if (!n) continue
        total[c] = (total[c] || 0) + n
        any = true
      }
      if (!any || !backlog(report).length || !isLeader() || paused()) break
      log.info?.(`[slot-reconcile] backlog in ${backlog(report).join(',')}; scanning again (round ${rounds + 1})`)
    }
    if (report?.reconcile && rounds > 1) {
      report.reconcile.rounds = rounds
      report.reconcile.fixed_total = Object.fromEntries(AUTOFIX_CLASSES.map((c) => [c, total[c] || 0]))
      if (isLeader()) runner.save(report)
      lastTick = { ...lastTick, rounds, fixed_total: report.reconcile.fixed_total }
    }
    return report
  }

  const loop = createLeaderLoop({
    run: drain,
    intervalMs: RECONCILE_INTERVAL_MS,
    firstDelayMs: FIRST_TICK_MS,
    isLeader,
    enabled: () => settings().enabled,
    onError: (e) => {
      lastTick = { at: new Date(now()).toISOString(), error: String(e?.message || e) }
      log.warn?.(`[slot-reconcile] ${lastTick.error}`)
    },
  })

  return {
    runner,
    runNow: (opts = {}) => loop.runNow({ manual: true, ...opts }),
    tick: () => loop.tick(),
    start: () => void loop.start(),
    stop: () => loop.stop(),
    get running() {
      return loop.running || runner.running
    },
    get lastTick() {
      return lastTick
    },
  }
}
