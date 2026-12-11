/**
 * The slot lifecycle routes (/api/panel/lifecycle/*) and the three leader jobs behind them: the judge,
 * the reconciler and the retirer (docs/slot-lifecycle-design.zh.md). Built once per panel handler; the
 * jobs themselves are created on first use, because some handlers are built without paths (route-only
 * tests, ACL checks).
 */
import fs from 'node:fs'
import path from 'node:path'
import { getPgPool } from '../db/database.mjs'
import { SettingsRepo } from '../db/repos/settings-repo.mjs'
import { getSlotIdentityPgAsync } from '../db/repos/slot-identities-repo.mjs'
import { reloadActiveVm } from '../core/config.mjs'
import { HOLD_MAINTENANCE } from '../pool/schedule-state.mjs'
import { formatNodeKey } from '../scheduler/scheduler-runtime.mjs'
import { removeSharedCodexAccount } from '../transport/codex-kernel-supervisor.mjs'
import { egressEnabled, isLocalEgressId, stopProxyEgress } from '../vm/egress.mjs'
import { clearEgressResidueItems } from '../vm/egress-maintenance.mjs'
import {
  listSlotArchiveRecords,
  pruneSlotArchives,
  readSlotArchiveRecord,
  slotArchiveRoot,
  slotArchiveUsage,
  updateSlotArchiveRecord,
} from '../vm/slot-archive.mjs'
import { classifySlot, createSlotJudge, probeOutcome, slotAvailability } from '../vm/slot-judge.mjs'
import { createSlotReconciler } from '../vm/slot-reconciler.mjs'
import { createSlotRetirer, DEFAULT_DRAIN_TIMEOUT_SEC, lifecycleView } from '../vm/slot-retire.mjs'
import { destroySlot } from '../vm/slot-runtime.mjs'
import { clearActiveVmFromDb, removeVmFromDbConfirmed } from '../vm/vm-db-sync.mjs'
import { invalidateVmSlotReadCache, isValidVmId, withVmLock } from '../vm/vm-file.mjs'
import { isCodexVm } from '../vm/vm-kind.mjs'
import { exportVmPackage } from '../vm/vm-package.mjs'
import {
  clearActiveVm,
  clearScheduleHold,
  clearUnschedulable,
  getActiveVmId,
  getVm,
  listVms,
  markUnschedulable,
  patchVmRecord,
  setScheduleHold,
  waitForSlotDrain,
} from '../vm/vm-registry.mjs'
import { panelIdentity } from './panel-acl.mjs'
import * as panel from './panel-api.mjs'
import { createSlotInventoryRunner } from './slot-inventory-runner.mjs'

/**
 * @param {object} env from createPanelHandler: its ctx, the response helpers, and the panel-routes helpers
 *   the retirer shares with the delete route (teardownSlot, forgetNodeSlot, codexComputerDir).
 */
export function createLifecycleRoutes(env) {
  const { ctx, json, readBody, resolveSchedulerRuntime, teardownSlot, forgetNodeSlot, codexComputerDir } = env
  const cfg = ctx.cfg
  const proxyPool = ctx.proxyPool
  const accountQuota = ctx.accountQuota
  const vmTestSchedule = ctx.vmTestSchedule
  const lifecycleTracker = ctx.lifecycleTracker || null
  const slotRegistry = ctx.slotRegistry || null
  const supplierTagStore = env.supplierTagStore
  const applyVmRpm = (...args) => ctx.applyVmRpm(...args)
  const applyVmConcurrency = (...args) => ctx.applyVmConcurrency(...args)
  const refreshWorkerCredentialForVm = (...args) => ctx.refreshWorkerCredentialForVm(...args)
  const archiveRootOf = () => slotArchiveRoot(cfg.paths.data || path.join(cfg.paths.project, 'data'))

  // Built on first use: some handlers are created without paths (route-only tests, ACL checks).
  let slotRetirerInstance = null
  const getSlotRetirer = () => {
    slotRetirerInstance ||= createPanelSlotRetirer()
    return slotRetirerInstance
  }
  if (ctx.onSlotRetirer && cfg?.paths?.project) ctx.onSlotRetirer(getSlotRetirer())
  let slotReconcilerInstance = null
  const getSlotReconciler = () => {
    slotReconcilerInstance ||= createPanelSlotReconciler()
    return slotReconcilerInstance
  }
  if (ctx.onSlotReconciler && cfg?.paths?.project) ctx.onSlotReconciler(getSlotReconciler())
  let slotJudgeInstance = null
  const getSlotJudge = () => {
    slotJudgeInstance ||= createPanelSlotJudge()
    return slotJudgeInstance
  }
  if (ctx.onSlotJudge && cfg?.paths?.project) ctx.onSlotJudge(getSlotJudge())
  const lifecycleRuntime = () => ctx.schedulerRuntime || ctx.poolScheduler?.schedulerRuntime || null
  /** Rust node view by slot id (claude_vm:<id> / codex_vm:<id>). */
  async function liveNodesBySlot() {
    const snap = await Promise.resolve(lifecycleRuntime()?.fetchLiveSnapshot?.()).catch(() => null)
    const out = new Map()
    for (const n of snap?.nodes || []) {
      const m = /^(?:claude_vm|codex_vm):(.+)$/.exec(String(n?.node_key || ''))
      if (m) out.set(m[1], n)
    }
    return out
  }
  /** One slot as the lifecycle page lists it. */
  function lifecycleSlotRow(vm, live, { evidence = false, unavailableSince = {} } = {}) {
    const lc = lifecycleView(vm)
    const verdict = classifySlot(vm, { liveNode: live })
    const avail = slotAvailability(vm, live)
    const since = unavailableSince[vm.id]
    return {
      id: vm.id,
      name: vm.display_name || vm.name || null,
      slot_code: vm.slot_code || null,
      provider: isCodexVm(vm) ? 'openai' : 'anthropic',
      email: vm.claude?.email || vm.codex?.email || null,
      owner_user_id: vm.owner_user_id ?? null,
      status: vm.status || null,
      schedule_off: vm.schedule_off === true,
      unschedulable: vm.unschedulable ? { reason: vm.unschedulable.reason, at: vm.unschedulable.at || null } : null,
      hold: vm.schedule_hold ? { reason: vm.schedule_hold.reason } : null,
      auto_stop: vm.auto_stop?.state ? { state: vm.auto_stop.state, due_at: vm.auto_stop.due_at || null } : null,
      lifecycle: lc || { state: 'active', since: null },
      class: verdict.class,
      // 「调度开关」 is schedule_off; 「当前可用」 is this.
      availability: {
        available: avail.available,
        reasons: avail.reasons,
        unavailable_since: !avail.available && since ? new Date(since).toISOString() : null,
      },
      ...(evidence ? { evidence: vm.lifecycle?.evidence || [], verdict } : {}),
    }
  }

  async function handleLifecycleRoute(req, res, url, p) {
    const project = cfg.paths.project
    const actor = panelIdentity(req).user || panelIdentity(req).role || 'operator'
    const judge = getSlotJudge()
    if (req.method === 'GET' && p === '/api/panel/lifecycle/slots') {
      const live = await liveNodesBySlot()
      const state = url.searchParams.get('state')
      const cls = url.searchParams.get('class')
      const unavailableSince = judge.unavailableSince()
      const all = listVms(project)
        .filter((v) => !/^gemini[-:]/.test(String(v.id)))
        .map((v) => lifecycleSlotRow(getVm(project, v.id) || v, live.get(v.id) || null, { unavailableSince }))
      const counts = { states: {}, classes: {}, on_but_unavailable: 0 }
      for (const r of all) {
        counts.states[r.lifecycle.state] = (counts.states[r.lifecycle.state] || 0) + 1
        counts.classes[r.class] = (counts.classes[r.class] || 0) + 1
        if (!r.schedule_off && !r.availability.available) counts.on_but_unavailable++
      }
      // ?on_unavailable=1: 「开着但用不了」 — switched on, but the scheduler cannot use it.
      const onUnavailable = url.searchParams.get('on_unavailable') === '1'
      const items = all.filter(
        (r) =>
          (!state || r.lifecycle.state === state) &&
          (!cls || r.class === cls) &&
          (!onUnavailable || (!r.schedule_off && !r.availability.available)),
      )
      return json(res, 200, panel.ok({ items, counts, judge: judge.stats() }))
    }
    let m = /^\/api\/panel\/lifecycle\/slots\/([^/]+)$/.exec(p)
    if (req.method === 'GET' && m) {
      const vm = getVm(project, m[1])
      if (!vm) return json(res, 404, { ok: false, error: { code: 'vm_not_found', message: 'vm not found' } })
      const live = await liveNodesBySlot()
      return json(
        res,
        200,
        panel.ok(
          lifecycleSlotRow(vm, live.get(vm.id) || null, { evidence: true, unavailableSince: judge.unavailableSince() }),
        ),
      )
    }
    m = /^\/api\/panel\/lifecycle\/slots\/([^/]+)\/(quarantine|restore|retire)$/.exec(p)
    if (req.method === 'POST' && m) {
      const [, id, action] = m
      if (!isValidVmId(id))
        return json(res, 400, { ok: false, error: { code: 'invalid_vm_id', message: 'invalid vm id' } })
      const body = await readBody(req, 8192).catch(() => ({}))
      let r
      if (action === 'quarantine') r = judge.quarantine(id, { actor, note: body?.note || null })
      else if (action === 'restore') r = await judge.restore(id, { actor, dryRun: body?.dry_run === true })
      else {
        if (!getVm(project, id))
          return json(res, 404, { ok: false, error: { code: 'vm_not_found', message: 'vm not found' } })
        r = await getSlotRetirer().retireNow(id, { actor, source: 'lifecycle_page' })
        if (r?.ok !== false)
          r = { ok: true, retire: lifecycleView(getVm(project, id))?.retire || null, archived: !!r.archived }
      }
      if (r?.ok === false)
        return json(res, r.status || r.httpStatus || 409, {
          ok: false,
          error: { code: r.code || 'lifecycle_failed', message: r.error || r.code || 'failed' },
          ...(r.recheck ? { recheck: r.recheck } : {}),
        })
      return json(res, 200, panel.ok(r))
    }
    if (req.method === 'POST' && p === '/api/panel/lifecycle/retire') {
      const body = await readBody(req, 65536).catch(() => ({}))
      const ids = Array.isArray(body?.ids) ? body.ids.map(String).filter(isValidVmId).slice(0, 200) : []
      if (!ids.length) return json(res, 400, { ok: false, error: { code: 'ids_required', message: 'ids required' } })
      const dryRun = body?.dry_run !== false
      const results = []
      for (const id of ids) {
        const vm = getVm(project, id)
        if (!vm) {
          results.push({ id, ok: false, code: 'vm_not_found' })
          continue
        }
        if (dryRun) {
          results.push({
            id,
            ok: true,
            dry_run: true,
            state: vm.lifecycle?.state || 'active',
            email: vm.claude?.email || null,
          })
          continue
        }
        const r = await getSlotRetirer().begin(id, { actor, source: 'lifecycle_batch' })
        results.push({ id, ok: r?.ok !== false, ...(r?.ok === false ? { code: r.code } : {}) })
      }
      return json(res, 200, panel.ok({ dry_run: dryRun, results }))
    }
    if (req.method === 'GET' && p === '/api/panel/lifecycle/archived') {
      const root = archiveRootOf()
      const items = listSlotArchiveRecords(root, { newestFirst: true, limit: 500 }).map((a) => {
        const rec = a.record || {}
        return {
          slot_id: a.slot_id,
          archived_at: rec.retired_at || new Date(a.at).toISOString(),
          email: rec.vm?.claude?.email || rec.vm?.codex?.email || null,
          slot_code: rec.vm?.slot_code || null,
          source: rec.retire?.source || null,
          actor: rec.retire?.actor || null,
          missing: rec.missing || [],
          bytes: rec.bytes || null,
          proxy_id: rec.proxy?.id || null,
          deferred_remote: rec.deferred_remote || null,
        }
      })
      return json(res, 200, panel.ok({ items, usage: slotArchiveUsage({ root }) }))
    }
    if (req.method === 'POST' && p === '/api/panel/lifecycle/reconcile/fix') {
      const body = await readBody(req, 8192).catch(() => ({}))
      const classes = Array.isArray(body?.classes) ? body.classes.map(String) : []
      if (!classes.length)
        return json(res, 400, { ok: false, error: { code: 'classes_required', message: 'classes required' } })
      const reconciler = getSlotReconciler()
      if (body?.dry_run !== false) {
        const last = reconciler.runner.readLast()
        const items = (last?.items || []).filter((it) => classes.includes(it.check) && it.fixable && it.confirmed)
        return json(res, 200, panel.ok({ dry_run: true, items, at: last?.reconcile?.at || null }))
      }
      if (judge.breakerTripped())
        return json(res, 409, { ok: false, error: { code: 'lifecycle_breaker', message: '熔断中，先复位再修复' } })
      // Drains the confirmed backlog of these classes (several scans when the per-scan limit holds some
      // back). A long drain goes on in the background; its totals show in the report.
      const run = reconciler.runNow({ classes })
      const report = await Promise.race([run, new Promise((r) => setTimeout(() => r(undefined), 20_000).unref?.())])
      if (report === undefined) return json(res, 202, panel.ok({ dry_run: false, started: true }))
      return json(res, 200, panel.ok({ dry_run: false, reconcile: report?.reconcile || null }))
    }
    if (req.method === 'POST' && p === '/api/panel/lifecycle/breaker/reset') {
      return json(res, 200, panel.ok({ breaker: judge.resetBreaker(actor) }))
    }
    if (req.method === 'POST' && p === '/api/panel/lifecycle/judge/run') {
      // A tick can take minutes (rechecks); it runs in the background and the result shows in stats.
      const already = judge.running
      void judge.runNow()
      return json(res, 202, panel.ok({ started: !already, running: true, stats: judge.stats() }))
    }
    return false
  }

  function createPanelSlotJudge() {
    const project = cfg.paths.project
    const dataDir = cfg.paths.data || path.join(project, 'data')
    const unrest = (id) => {
      const vm = getVm(project, id)
      const rt = lifecycleRuntime()
      const key = formatNodeKey(isCodexVm(vm) ? 'codex_vm' : 'claude_vm', id)
      if (typeof rt?.unrestNode === 'function') void rt.unrestNode(key).catch(() => {})
      else if (isCodexVm(vm)) ctx.poolScheduler?.unrestCodexNode?.(id)
      else ctx.poolScheduler?.unrestVmNode?.(id)
    }
    return createSlotJudge({
      listVmIds: () => listVms(project).map((v) => v.id),
      getVm: (id) => getVm(project, id),
      patchVm: (id, fn) => patchVmRecord(project, id, fn),
      liveNodes: liveNodesBySlot,
      refreshCredential: async (vm) => {
        const d = await refreshWorkerCredentialForVm({
          vmId: vm.id,
          vmPath: path.join(project, 'vms', `${vm.id}.json`),
          homeDir: path.join(project, 'vms', vm.id, 'cli-home'),
          vm,
          force: true,
        })
        return {
          ok: !!d?.ok,
          code: d?.error?.code || d?.refresh_class || null,
          error: d?.error?.message || null,
          exclusive: d?.refresh_attempt?.exclusive === true,
        }
      },
      probe: async (vm) => {
        const r = await panel.buildProbeOne({
          cfg,
          accountQuota,
          id: vm.id,
          hop: true,
          // A recheck must reach upstream: skip the usage cache and the probe backoff.
          force: true,
          routingConfig: ctx.routingConfig,
          slotRegistry,
          lifecycleTracker,
          applyVmConcurrency,
          applyVmRpm,
        })
        if (r?.status) return { ok: false, code: r.body?.error?.code || null, error: r.body?.error?.message || null }
        return probeOutcome(r?.data)
      },
      unrest,
      clearUnschedulable: (id) => clearUnschedulable(project, id, { by: 'lifecycle', lifecycleTracker }),
      setUnschedulable: (id, reason, note) =>
        markUnschedulable(project, id, reason, note, { lifecycleTracker, skipLifecycle: true }),
      beginRetire: (id) => getSlotRetirer().begin(id, { actor: 'system', source: 'lifecycle_auto_retire' }),
      recordEvent: (ev) => lifecycleTracker?.recordEvent?.(ev),
      getSettings: () => new SettingsRepo().get('slot_lifecycle', {})?.judge || {},
      isLeader: () => (typeof ctx.isLeader === 'function' ? ctx.isLeader() !== false : true),
      stateFile: path.join(dataDir, 'slot-inventory', 'judge-state.json'),
    })
  }
  function createPanelSlotReconciler() {
    const project = cfg.paths.project
    const dataDir = cfg.paths.data || path.join(project, 'data')
    const archiveRoot = archiveRootOf()
    return createSlotReconciler({
      runner: createSlotInventoryRunner({ projectRoot: project, dataDir }),
      stateFile: path.join(dataDir, 'slot-inventory', 'reconcile-state.json'),
      isLeader: () => (typeof ctx.isLeader === 'function' ? ctx.isLeader() !== false : true),
      getSettings: () => new SettingsRepo().get('slot_lifecycle', {}) || {},
      getVm: (id) => getVm(project, id),
      listVmIds: () => listVms(project).map((v) => v.id),
      watchdog: ctx.kernelWatchdog || null,
      unbindProxy: (proxyId, vmId) => proxyPool.unbind(proxyId, vmId),
      accountOfSlot: (vmId) => accountOfMissingSlot(vmId),
      markRetired: (proxyId, entry) => proxyPool.markRetired(proxyId, entry),
      flushProxies: async () => (await proxyPool.flushConfirmed?.()) ?? { ok: true },
      removeVmRows: (id) => removeVmFromDbConfirmed(id),
      paused: () => getSlotJudge().breakerTripped(),
      proxyBoundIds: (id) => proxyPool.getById(id)?.bound_vm_ids ?? null,
      stopEgress: (id) => {
        if (egressEnabled()) stopProxyEgress(project, id)
      },
      cleanEgressResidue: (items) =>
        clearEgressResidueItems({
          projectRoot: project,
          proxyIds: (proxyPool.snapshot().proxies || []).map((p) => p.id),
          vmIds: listVms(project).map((v) => v.id),
          items,
        }),
      listDeferredRemote: () =>
        listSlotArchiveRecords(archiveRoot).flatMap((a) => {
          const rec = a.record
          const d = rec?.deferred_remote
          return d && !d.destroyed_at && rec.vm ? [{ id: a.slot_id, dir: a.dir, node_id: d.node_id, at: d.at }] : []
        }),
      destroyDeferredRemote: async (it) => {
        const rec = readSlotArchiveRecord(it.archive_dir)
        if (!rec?.vm) return { ok: false, code: 'archive_record_missing' }
        try {
          await ctx.clusterManager?.confirmNodeUnreachable?.(it.node_id)
          return { ok: false, code: 'node_unreachable' }
        } catch (err) {
          if (err?.code !== 'node_reachable') throw err
        }
        const gone = await destroySlot(rec.vm, { requireConfirmation: true })
        if (!gone?.ok) return { ok: false, code: gone?.code || 'vm_destroy_failed', error: gone?.error }
        updateSlotArchiveRecord(it.archive_dir, {
          deferred_remote: { ...rec.deferred_remote, destroyed_at: new Date().toISOString() },
        })
        return { ok: true, result: { action: gone.action || 'destroyed' } }
      },
      archiveUsage: () => slotArchiveUsage({ root: archiveRoot }),
      pruneArchives: () => {
        const r = pruneSlotArchives({ root: archiveRoot })
        return r.removed.length ? { removed: r.removed.length } : false
      },
      clearTestSchedule: (id) => vmTestSchedule?.remove?.(id),
      clearActiveVm: (where, id) => {
        const current = where === 'file' ? getActiveVmId(project) : new SettingsRepo().get('active_vm', null)
        if (current !== id) return false
        clearPanelActiveVm(project)
        return true
      },
      syncScheduler: async (reason) => resolveSchedulerRuntime()?.syncConfigNow?.(reason),
      recordEvent: (ev) => lifecycleTracker?.recordEvent?.(ev),
    })
  }
  /** The account a slot without a file belonged to: slot_identities and accounts outlive the slot. */
  async function accountOfMissingSlot(vmId) {
    const pg = getPgPool()
    if (!pg) return null
    try {
      const ident = await getSlotIdentityPgAsync(pg, vmId)
      const acc = await pg.query('SELECT email FROM accounts WHERE vm_id = $1 OR id = $1 LIMIT 1', [vmId])
      const email = ident?.email || acc?.rows?.[0]?.email || null
      if (!email) return null
      return { provider: ident?.provider || null, email, account_uuid: null }
    } catch {
      return null
    }
  }
  function clearPanelActiveVm(project) {
    clearActiveVm(project)
    try {
      clearActiveVmFromDb()
    } catch {}
    try {
      reloadActiveVm(cfg)
    } catch {}
  }
  function createPanelSlotRetirer() {
    const project = cfg.paths.project
    return createSlotRetirer({
      projectRoot: project,
      archiveRoot: archiveRootOf(),
      getVm,
      patchVm: patchVmRecord,
      listVms,
      withVmLock: (id, fn) => withVmLock(path.join(project, 'vms', `${id}.json`), fn),
      drainTimeoutSec: () => {
        const v = Number(new SettingsRepo().get('slot_lifecycle', {})?.drain_timeout_sec)
        return Number.isFinite(v) && v >= 0 && v <= 3600 ? v : DEFAULT_DRAIN_TIMEOUT_SEC
      },
      ownerId: `${process.env.VM2API_COLOR || process.env.HOSTNAME || 'vm2api'}:${process.pid}`,
      isLeader: () => (typeof ctx.isLeader === 'function' ? ctx.isLeader() !== false : true),
      watchdog: ctx.kernelWatchdog || null,
      waitForSlotDrain: (ids, opts) => waitForSlotDrain(ctx.poolScheduler, ids, opts),
      maintenanceHold: {
        apply: (id, tag) => setScheduleHold(project, id, HOLD_MAINTENANCE, { tag }),
        clear: (id, tag) => clearScheduleHold(project, id, HOLD_MAINTENANCE, { tag }),
        restore: (id, hold) => setScheduleHold(project, id, hold.reason, hold.detail),
      },
      exportPackage: (id) => exportVmPackage(project, id, proxyPool),
      teardown: (vm, { force }) =>
        force ? forgetNodeSlot(vm, ctx.cragSubscription, ctx.clusterManager) : teardownSlot(vm, ctx.cragSubscription),
      removeCodexAccount: (vm) =>
        (ctx.codexKernelOps?.removeSharedCodexAccount || removeSharedCodexAccount)(vm.id, { projectRoot: project }),
      proxyPool,
      isLocalProxy: (id) => isLocalEgressId(id),
      stopProxyEgress: (proxyId) => {
        if (egressEnabled()) stopProxyEgress(project, proxyId)
      },
      syncScheduler: async (reason) => {
        const rt = resolveSchedulerRuntime()
        if (typeof rt?.syncConfigNow !== 'function') return { ok: true, skipped: 'no_runtime' }
        return rt.syncConfigNow(reason)
      },
      unrestNode: (id) => ctx.poolScheduler?.unrestVmNode?.(id),
      supplierTags: supplierTagStore,
      testSchedule: vmTestSchedule,
      activeVm: {
        get: () => getActiveVmId(project),
        clear: () => clearPanelActiveVm(project),
      },
      removeVmRows: (id) => removeVmFromDbConfirmed(id),
      markIdentityInactive: (id, provider) => slotRegistry?.markSlotInactive?.(id, provider),
      recordEvent: (ev) => lifecycleTracker?.recordEvent?.(ev),
      onCredentialEnded: (ev) => lifecycleTracker?.onCredentialEnded?.(ev),
      removeSlotFiles: (vm) => {
        fs.rmSync(path.join(project, 'vms', vm.id), { recursive: true, force: true })
        if (isCodexVm(vm)) fs.rmSync(codexComputerDir(project, vm.id), { recursive: true, force: true })
        fs.rmSync(path.join(project, 'vms', `${vm.id}-chat.json`), { force: true })
        fs.rmSync(path.join(project, 'vms', `${vm.id}.json`), { force: true })
      },
      invalidateVmCache: (id) => invalidateVmSlotReadCache(project, id),
    })
  }

  return { getSlotRetirer, getSlotReconciler, getSlotJudge, handleLifecycleRoute }
}
