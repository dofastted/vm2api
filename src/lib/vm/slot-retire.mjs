/**
 * Slot retire pipeline (docs/slot-lifecycle-design.zh.md §4): the only way a Claude/Codex slot is removed.
 *
 *   lock → drain → archive → destroy_and_release → proxy → records
 *
 * Each step is idempotent; its name is appended to `vm.lifecycle.retire.done` before the next one
 * starts, so a crash, a color switch or a failed step resumes where it stopped.
 * - Nothing is destroyed until `archive` has written and read back the slot package.
 * - Until `destroy_and_release` starts, `cancel` puts the slot back in service.
 * - One lease per slot keeps blue and green off the same run; only the leader runs steps.
 * - `lifecycle.state = 'retiring'` is persisted at `begin`; the watchdog, startup revive, credential
 *   refresh, bulk kernel sync and every per-slot panel write read it, in any process.
 * - The leader executor runs one slot at a time, so CRAG roster changes stay serial per host.
 *
 * Side effects are injected (createSlotRetirer) so the pipeline runs in tests without docker or PG.
 */
import crypto from 'node:crypto'
import fs from 'node:fs'
import path from 'node:path'
import { pruneSlotArchives, updateSlotArchiveRecord, writeSlotArchive } from './slot-archive.mjs'
import { normalizeVmKind } from './vm-kind.mjs'

export const RETIRE_STEPS = Object.freeze(['lock', 'drain', 'archive', 'destroy_and_release', 'proxy', 'records'])
/** Before this step nothing is destroyed, so the run can still be cancelled. */
const POINT_OF_NO_RETURN = 'destroy_and_release'

const LEASE_MS = 120_000
const TICK_MS = 15_000
const PRUNE_EVERY_MS = 3_600_000
const MAX_ATTEMPTS = 50
export const DEFAULT_DRAIN_TIMEOUT_SEC = 120

export function isRetiring(vm) {
  return vm?.lifecycle?.state === 'retiring'
}

/** The lifecycle as the panel, the slot list and API responses show it. Absent → an ordinary active slot. */
export function lifecycleView(vm) {
  const lc = vm?.lifecycle
  if (!lc?.state) return null
  const r = lc.retire
  return {
    state: lc.state,
    since: lc.since || null,
    ...(lc.reason ? { reason: lc.reason } : {}),
    ...(lc.class ? { class: lc.class } : {}),
    ...(lc.recheck ? { recheck: lc.recheck } : {}),
    ...(lc.heal ? { heal: lc.heal } : {}),
    ...(lc.manual ? { manual: lc.manual } : {}),
    ...(lc.migrated ? { migrated: true } : {}),
    ...(r
      ? {
          retire: {
            run_id: r.run_id,
            step: r.step,
            done: [...(r.done || [])],
            started_at: r.started_at,
            attempts: r.attempts || 0,
            last_error: r.last_error ? { step: r.last_error.step, code: r.last_error.code, at: r.last_error.at } : null,
            ...(r.archive?.missing?.length ? { archive_missing: r.archive.missing } : {}),
            ...(r.deferred_remote ? { deferred_remote: r.deferred_remote } : {}),
          },
        }
      : {}),
  }
}

export function createSlotRetirer(deps) {
  const {
    projectRoot,
    archiveRoot,
    getVm,
    patchVm,
    listVms,
    withVmLock = async (_id, fn) => fn(),
    drainTimeoutSec = () => DEFAULT_DRAIN_TIMEOUT_SEC,
    ownerId = `pid:${process.pid}`,
    now = () => Date.now(),
    isLeader = () => true,
    watchdog = null,
    waitForSlotDrain = async () => ({ ok: true }),
    maintenanceHold = null,
    exportPackage,
    slotHas = (vm) => ({
      // What a restore would need, judged by what the slot has on disk; gaps are recorded, not fatal.
      credential:
        providerOf(vm) === 'openai'
          ? Boolean(vm.codex?.email || vm.codex?.account_id)
          : fs.existsSync(path.join(projectRoot, 'vms', vm.id, 'cli-home', '.claude', 'credentials.json')),
      fingerprint: fs.existsSync(path.join(projectRoot, 'vms', vm.id, 'kvm', 'fingerprint')),
    }),
    teardown,
    removeCodexAccount = null,
    proxyPool = null,
    stopProxyEgress = null,
    isLocalProxy = () => false,
    syncScheduler = null,
    unrestNode = null,
    supplierTags = null,
    testSchedule = null,
    activeVm = null,
    removeVmRows,
    markIdentityInactive = null,
    recordEvent = null,
    onCredentialEnded = null,
    removeSlotFiles,
    invalidateVmCache = null,
    log = console,
  } = deps

  const iso = (ms = now()) => new Date(ms).toISOString()
  const providerOf = (vm) => normalizeVmKind(vm).platform
  const emailOf = (vm) => vm?.claude?.email || vm?.codex?.email || vm?.email || null
  const holdTag = (vm) => `retire:${vm.lifecycle.retire.run_id}`
  const quiet = (fn) => {
    try {
      return fn()
    } catch {}
  }

  let timer = null
  let halted = false
  let ticking = null
  let lastPrune = 0
  const running = new Map() // id -> in-process run

  function event(vm, eventType, extra = {}) {
    try {
      recordEvent?.({
        slotId: vm.id,
        provider: providerOf(vm),
        slotCode: vm.slot_code || null,
        email: emailOf(vm),
        ownerUserId: vm.owner_user_id || null,
        eventType,
        actor: vm.lifecycle?.retire?.actor || 'system',
        ...extra,
      })
    } catch (err) {
      log.warn?.(`[slot-retire] ${vm.id} event ${eventType} not recorded: ${err?.message || err}`)
    }
  }

  /** Patch the retire block; a no-op (no write) once the slot is no longer retiring, e.g. cancelled. */
  function patchRetire(id, fn) {
    return patchVm(projectRoot, id, (rec) => {
      if (!isRetiring(rec)) return false
      rec.lifecycle.retire ||= {}
      fn(rec.lifecycle.retire, rec)
    })
  }

  /** Record the intent (idempotent). A later call may add force/skip_drain to the same run, never remove them. */
  async function begin(id, { actor = 'operator', force = false, skipDrain = false, source = 'panel' } = {}) {
    return withVmLock(id, async () => {
      const vm = getVm(projectRoot, id)
      if (!vm) return { ok: false, code: 'vm_not_found' }
      const opts = { ...(force ? { force: true } : {}), ...(skipDrain ? { skip_drain: true } : {}) }
      if (isRetiring(vm)) {
        const saved = patchRetire(id, (r) => {
          r.opts = { ...(r.opts || {}), ...opts }
        })
        return { ok: true, resumed: true, vm: saved }
      }
      const startedAt = iso()
      const runId = crypto.randomUUID()
      const saved = patchVm(projectRoot, id, (rec) => {
        rec.lifecycle = {
          state: 'retiring',
          since: startedAt,
          // The lock replaces any hold the slot had (proxy cooldown, egress down…); cancel puts it back.
          prior_hold: rec.schedule_hold || null,
          retire: {
            run_id: runId,
            step: RETIRE_STEPS[0],
            done: [],
            started_at: startedAt,
            actor,
            source,
            opts,
            attempts: 0,
          },
        }
      })
      if (!saved) return { ok: false, code: 'vm_not_found' }
      event(saved, 'lifecycle_retiring', {
        reason: source,
        idempotencyKey: `lifecycle:${id}:retiring:${startedAt}`,
        meta: { run_id: runId, force, skip_drain: skipDrain },
      })
      return { ok: true, resumed: false, vm: saved }
    })
  }

  const leaseLive = (r) => Boolean(r?.lease && Date.parse(r.lease.until) > now())

  /** Take or renew the lease. Another live owner → busy. */
  async function acquireLease(id) {
    return withVmLock(id, async () => {
      const vm = getVm(projectRoot, id)
      if (!vm || !isRetiring(vm)) return { ok: false, code: vm ? 'not_retiring' : 'vm_not_found' }
      const lease = vm.lifecycle.retire?.lease
      if (leaseLive(vm.lifecycle.retire) && lease.owner !== ownerId) {
        return { ok: false, code: 'retire_lease_held', owner: lease.owner, until: lease.until }
      }
      patchRetire(id, (r) => {
        r.lease = { owner: ownerId, until: iso(now() + LEASE_MS) }
      })
      return { ok: true }
    })
  }

  function releaseLease(id) {
    quiet(() =>
      patchRetire(id, (r) => {
        if (r.lease?.owner === ownerId) delete r.lease
      }),
    )
  }

  // ---- steps: each returns { ok } or { ok:false, code, error, pending? } ---------------------------

  /**
   * Unbind the slot's exit and reserve it for the account (§4.4). With `onlyIfLost`, do it only if the
   * release is no longer there.
   */
  async function releaseProxy(vm, { onlyIfLost = false } = {}) {
    if (!proxyPool) return { ok: true }
    const proxyId = vm.proxy?.id || null
    if (onlyIfLost) {
      const p = proxyId ? proxyPool.getById?.(proxyId) : null
      const bound = Boolean(proxyPool.findByVmId?.(vm.id)) || (p?.bound_vm_ids || []).includes(vm.id)
      const needsReserve =
        Boolean(p) && !isLocalProxy(proxyId) && Boolean(emailOf(vm) || vm.claude?.account_uuid || vm.account_uuid)
      const reserved = !needsReserve || (p.retired_for || []).some((e) => e?.slot_id === vm.id)
      if (!bound && reserved) return { ok: true }
      log.warn?.(`[slot-retire] ${vm.id}: exit ${proxyId} lost its release (colour switch?); releasing again`)
    }
    proxyPool.unbindVm(vm.id)
    if (proxyId && !isLocalProxy(proxyId)) {
      // Recorded per account; a slot that never logged in has none and reserves nothing.
      proxyPool.markRetired(proxyId, {
        provider: providerOf(vm),
        email: emailOf(vm) ? String(emailOf(vm)).toLowerCase() : null,
        account_uuid: vm.claude?.account_uuid || vm.account_uuid || null,
        slot_id: vm.id,
        at: iso(),
      })
    }
    const flushed = (await proxyPool.flushConfirmed?.()) ?? { ok: true }
    if (!flushed.ok)
      return { ok: false, code: 'proxy_persist_failed', error: flushed.error || 'proxy pool not persisted' }
    if (proxyId && stopProxyEgress && !(proxyPool.getById?.(proxyId)?.bound_vm_ids || []).length) {
      try {
        await stopProxyEgress(proxyId)
      } catch (err) {
        return { ok: false, code: 'egress_stop_failed', error: err?.message || String(err) }
      }
    }
    return { ok: true }
  }

  const steps = {
    async lock(vm) {
      quiet(() => maintenanceHold?.apply(vm.id, holdTag(vm)))
      await watchdog?.hold?.(vm.id, holdTag(vm))
      return { ok: true }
    },

    /** Never blocks: in-flight requests are re-checked on the next pass, until drain_timeout_sec. */
    async drain(vm) {
      const r = vm.lifecycle.retire
      if (r.opts?.skip_drain) return { ok: true }
      const drained = await waitForSlotDrain([vm.id], { timeoutMs: 0 })
      if (drained?.ok) return { ok: true }
      if (now() - Date.parse(r.started_at) >= drainTimeoutSec() * 1000) {
        log.warn?.(
          `[slot-retire] ${vm.id} still has ${drained?.inflight ?? '?'} in flight after drain timeout; proceeding`,
        )
        return { ok: true }
      }
      return { ok: false, pending: true, code: 'slot_draining', error: `在途请求未结束（${drained?.inflight ?? '?'}）` }
    },

    async archive(vm) {
      let exported
      try {
        exported = exportPackage(vm.id)
      } catch (err) {
        exported = { ok: false, error: err }
      }
      if (!exported?.ok) {
        const e = exported?.error
        return { ok: false, code: 'archive_export_failed', error: e?.message || String(e || 'export failed') }
      }
      const r = vm.lifecycle.retire
      const written = writeSlotArchive({
        root: archiveRoot,
        vm,
        pkg: exported.package,
        retiredAt: Date.parse(r.started_at) || now(),
        expect: slotHas(vm),
        record: {
          retire: { run_id: r.run_id, actor: r.actor, source: r.source },
          supplier_tag: quiet(() => supplierTags?.get?.('vm', vm.id)) || null,
          proxy: vm.proxy
            ? { id: vm.proxy.id, host: vm.proxy.host, port: vm.proxy.port, scheme: vm.proxy.scheme }
            : null,
        },
      })
      if (!written.ok) return { ok: false, code: 'archive_failed', error: `${written.code}: ${written.error}` }
      patchRetire(vm.id, (rr) => {
        rr.archive = { dir: written.dir, sha256: written.sha256, bytes: written.bytes, missing: written.missing }
      })
      return { ok: true }
    },

    async destroy_and_release(vm) {
      if (providerOf(vm) === 'openai' && removeCodexAccount) {
        const r = await Promise.resolve(removeCodexAccount(vm)).catch((e) => ({
          ok: false,
          error: e?.message || String(e),
        }))
        // 404: already gone (a retried run). Anything else short of ok blocks the step.
        if (!r?.ok && r?.status !== 404)
          return { ok: false, code: 'codex_account_remove_failed', error: r?.error || r?.code || r?.reason || 'failed' }
      }
      const gone = await teardown(vm, { force: Boolean(vm.lifecycle.retire.opts?.force) })
      if (!gone?.ok) {
        // Force is only for an unreachable node; once it answers again, the next try is a normal teardown.
        if (gone?.code === 'node_reachable') patchRetire(vm.id, (r) => delete r.opts?.force)
        return {
          ok: false,
          code: gone?.code || 'vm_destroy_failed',
          error: gone?.error || 'teardown failed',
          httpStatus: gone?.httpStatus,
        }
      }
      patchRetire(vm.id, (r) => {
        if (gone.node)
          r.deferred_remote = {
            node_id: gone.node.id || gone.node.node_id || null,
            state: gone.node.state || null,
            at: iso(),
          }
        if (gone.reclaim_pending) r.reclaim_pending = true
      })
      quiet(() => watchdog?.forget?.(vm.id))
      return { ok: true }
    },

    async proxy(vm) {
      return releaseProxy(vm)
    },

    /**
     * Last step. The slot files go before the DB rows: vms/<id>.json is mirrored into the `vms` row
     * on every write, so a write after the row delete would bring the row (and, at the next startup
     * reconcile, the slot) back. Without the file nothing can write it again; with the row still
     * there, startup rebuilds the file and this step runs again.
     */
    async records(vm, { quiesce }) {
      // A colour switch after the proxy step can bring back the old binding: the new leader loaded the
      // pool before that step, and its next write of the row restores it. Check again while the slot
      // record (and so the account) still exists.
      const again = await releaseProxy(vm, { onlyIfLost: true })
      if (!again.ok) return again
      const r = vm.lifecycle.retire
      quiet(() => supplierTags?.remove?.('vm', vm.id))
      quiet(() => testSchedule?.remove?.(vm.id))
      quiet(() => activeVm?.get?.() === vm.id && activeVm.clear?.())
      await Promise.resolve(quiet(() => unrestNode?.(vm.id))).catch(() => {})
      quiet(() => markIdentityInactive?.(vm.id, providerOf(vm)))
      if (vm.auto_stop?.state === 'pending') {
        const pending = vm.auto_stop
        event(vm, 'auto_close_cancelled', {
          reason: 'vm_deleted',
          detail: pending.reason,
          meta: { death_reason: pending.reason, detected_at: pending.detected_at, previous_due_at: pending.due_at },
          idempotencyKey: `auto_close_cancelled:${vm.id}:${pending.detected_at}:vm_deleted`,
        })
      }
      quiet(() =>
        onCredentialEnded?.({
          slotId: vm.id,
          provider: providerOf(vm),
          status: 'deleted',
          reason: 'vm_deleted',
          actor: r.actor,
        }),
      )
      if (r.archive?.dir) {
        try {
          updateSlotArchiveRecord(r.archive.dir, {
            final: { state: 'archived', finished_at: iso(), done: [...r.done, 'records'] },
            deferred_remote: r.deferred_remote || null,
          })
        } catch (err) {
          log.warn?.(`[slot-retire] ${vm.id} record.json final update failed: ${err?.message || err}`)
        }
      }
      quiesce()
      removeSlotFiles(vm)
      quiet(() => invalidateVmCache?.(vm.id))
      const attempt = (fn) => Promise.resolve(fn()).catch((e) => ({ ok: false, error: e?.message || String(e) }))
      const first = await attempt(() => removeVmRows(vm.id))
      // The scheduler snapshot is built from slot files, so only now does a sync drop the node.
      // Rust may flush sticky/penalty rows for it in between: remove the rows once more after it.
      const synced = await attempt(() => syncScheduler?.('slot_retire'))
      const removed = await attempt(() => removeVmRows(vm.id))
      const warnings = [
        ...(first?.ok || removed?.ok
          ? []
          : [`vms row: ${removed?.error || 'not confirmed'} (the DB mirror keeps retrying)`]),
        ...(synced && synced.ok === false && !synced.skipped ? [`scheduler sync: ${synced.error || 'failed'}`] : []),
      ]
      if (warnings.length) log.warn?.(`[slot-retire] ${vm.id} archived with warnings: ${warnings.join('; ')}`)
      event(vm, 'lifecycle_archived', {
        reason: r.source || 'panel',
        idempotencyKey: `lifecycle:${vm.id}:archived:${r.started_at}`,
        meta: {
          run_id: r.run_id,
          archive_dir: r.archive?.dir || null,
          archive_missing: r.archive?.missing || [],
          deferred_remote: r.deferred_remote || null,
          ...(warnings.length ? { warnings: warnings.map((w) => w.slice(0, 200)) } : {}),
        },
      })
      return {
        ok: true,
        final: true,
        summary: {
          ...(r.reclaim_pending ? { reclaim_pending: true } : {}),
          ...(r.deferred_remote ? { deferred_remote: r.deferred_remote } : {}),
          ...(r.archive?.missing?.length ? { archive_missing: r.archive.missing } : {}),
        },
      }
    },
  }

  /** Run the remaining steps for one slot under one lease. Returns { ok, archived?, pending?, step, code?, error? }. */
  async function runSteps(id) {
    if (halted || !isLeader()) return { ok: false, code: 'not_leader' }
    const lease = await acquireLease(id)
    if (!lease.ok) return lease
    let lost = null
    const renew = setInterval(() => {
      acquireLease(id)
        .then((r) => {
          if (!r.ok && r.code === 'retire_lease_held') lost = r
        })
        .catch(() => {})
    }, LEASE_MS / 4)
    renew.unref?.()
    const quiesce = () => clearInterval(renew)
    try {
      for (;;) {
        const vm = getVm(projectRoot, id)
        if (!vm) return { ok: true, archived: true, step: 'done' }
        if (!isRetiring(vm)) return { ok: false, code: 'not_retiring' }
        const r = vm.lifecycle.retire
        const next = RETIRE_STEPS.find((s) => !(r.done || []).includes(s))
        if (halted || !isLeader()) return { ok: false, code: 'not_leader', step: next }
        if (lost) return { ok: false, ...lost, step: next }
        let result
        try {
          result = await steps[next](vm, { quiesce })
        } catch (err) {
          result = { ok: false, code: `${next}_threw`, error: err?.message || String(err) }
        }
        if (result.final) return { ok: true, archived: true, step: 'done', summary: result.summary }
        if (!result.ok) {
          const saved = patchRetire(id, (rr) => {
            rr.step = next
            if (!result.pending) rr.attempts = (rr.attempts || 0) + 1
            rr.last_error = {
              step: next,
              code: result.code,
              error: String(result.error || '').slice(0, 500),
              at: iso(),
            }
          })
          const attempts = saved?.lifecycle?.retire?.attempts || 0
          if (!result.pending && (attempts === 1 || attempts % 10 === 0 || attempts === MAX_ATTEMPTS)) {
            event(saved || vm, attempts >= MAX_ATTEMPTS ? 'lifecycle_retire_stalled' : 'lifecycle_retire_failed', {
              reason: result.code,
              detail: String(result.error || '').slice(0, 300),
              meta: { run_id: r.run_id, step: next, attempts },
            })
          }
          return {
            ok: false,
            step: next,
            pending: Boolean(result.pending),
            code: result.code,
            error: result.error,
            httpStatus: result.httpStatus,
          }
        }
        patchRetire(id, (rr) => {
          rr.done = [...new Set([...(rr.done || []), next])]
          rr.step = RETIRE_STEPS.find((s) => !rr.done.includes(s))
          rr.last_error = null
        })
        log.info?.(`[slot-retire] ${id} ${next} done`)
      }
    } finally {
      quiesce()
      releaseLease(id)
    }
  }

  function runInBackground(id) {
    if (running.has(id)) return running.get(id)
    const p = runSteps(id)
      .catch((err) => ({ ok: false, code: 'retire_crashed', error: err?.message || String(err) }))
      .finally(() => running.delete(id))
    running.set(id, p)
    return p
  }

  const view = (id) => lifecycleView(getVm(projectRoot, id))?.retire || null

  /**
   * DELETE semantics (docs/slot-lifecycle-design.zh.md §4.3): an idle slot runs to the end; a busy one returns
   * `pending` once it is out of scheduling and the executor finishes it. Callers map this to HTTP.
   */
  async function retireNow(id, opts = {}) {
    const started = await begin(id, opts)
    if (!started.ok) return started
    if (running.has(id)) return { ok: true, pending: true, retire: view(id) }
    const done = await runInBackground(id)
    if (done.archived) return { ok: true, archived: true, summary: done.summary || {} }
    // Persisted as retiring: the leader (or the lease holder) finishes it.
    if (done.pending || done.code === 'retire_lease_held' || done.code === 'not_leader')
      return { ok: true, pending: true, retire: view(id) }
    if (done.step === 'archive') return { ok: false, code: 'archive_failed', error: done.error, retire: view(id) }
    // Past archive nothing can be lost: the slot stays out of scheduling and the executor retries.
    return { ok: false, code: done.code, error: done.error, httpStatus: done.httpStatus, retire: view(id) }
  }

  /** Put a retiring slot back in service. Only before anything was destroyed and while no run is about to destroy. */
  async function cancel(id, { actor = 'operator' } = {}) {
    const res = await withVmLock(id, async () => {
      const vm = getVm(projectRoot, id)
      if (!vm) return { ok: false, code: 'vm_not_found' }
      if (!isRetiring(vm)) return { ok: false, code: 'not_retiring' }
      const r = vm.lifecycle.retire || {}
      const done = r.done || []
      if (done.includes(POINT_OF_NO_RETURN) || (done.includes('archive') && (leaseLive(r) || running.has(id)))) {
        return {
          ok: false,
          code: 'retire_not_cancellable',
          error: '已开始销毁，不能撤销',
          retire: lifecycleView(vm).retire,
        }
      }
      patchVm(projectRoot, id, (rec) => {
        delete rec.lifecycle
      })
      return { ok: true, vm }
    })
    if (!res.ok) return res
    const { vm } = res
    quiet(() => maintenanceHold?.clear(id, holdTag(vm)))
    if (vm.lifecycle.prior_hold) quiet(() => maintenanceHold?.restore?.(id, vm.lifecycle.prior_hold))
    quiet(() => watchdog?.release?.(id, holdTag(vm)))
    const dir = vm.lifecycle.retire?.archive?.dir
    if (dir) quiet(() => updateSlotArchiveRecord(dir, { final: { state: 'cancelled', at: iso(), actor } }))
    event(vm, 'lifecycle_retire_cancelled', {
      reason: 'cancelled',
      actor,
      meta: { run_id: vm.lifecycle.retire?.run_id, done: vm.lifecycle.retire?.done || [] },
    })
    return { ok: true }
  }

  async function tick() {
    if (ticking || halted || !isLeader()) return
    ticking = (async () => {
      const ids = listVms(projectRoot)
        .filter(isRetiring)
        .map((vm) => vm.id)
      for (const id of ids) {
        if (halted || !isLeader()) break
        if ((getVm(projectRoot, id)?.lifecycle?.retire?.attempts || 0) >= MAX_ATTEMPTS) continue
        const r = await runInBackground(id)
        if (!r.ok && !r.pending && r.code !== 'retire_lease_held') {
          log.warn?.(`[slot-retire] ${id} stopped at ${r.step}: ${r.code} ${r.error || ''}`)
        }
      }
      if (now() - lastPrune >= PRUNE_EVERY_MS) {
        lastPrune = now()
        try {
          pruneSlotArchives({ root: archiveRoot, now: now() })
        } catch (err) {
          log.warn?.(`[slot-retire] archive prune failed: ${err?.message || err}`)
        }
      }
    })().finally(() => {
      ticking = null
    })
    return ticking
  }

  return {
    begin,
    runSteps,
    retireNow,
    cancel,
    tick,
    start() {
      halted = false
      if (timer) return
      timer = setInterval(() => void tick(), TICK_MS)
      timer.unref?.()
      void tick()
    },
    /** Stops scheduling and running steps; resolves after the step in progress (if any) finishes. */
    async stop() {
      halted = true
      clearInterval(timer)
      timer = null
      await Promise.allSettled([ticking, ...running.values()].filter(Boolean))
    },
    get running() {
      return [...running.keys()]
    },
  }
}
