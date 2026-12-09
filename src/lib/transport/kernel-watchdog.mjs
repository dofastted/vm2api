/**
 * Host watchdog for rust PID-1 slots (recovery level L4/L5).
 *
 * The kernel recovers its own CLI first (close slot, ping, restart CLI) and
 * reports `healthy:false` only after that budget is spent. Then this restarts
 * the container via ensureRustKernel, a bounded number of times with growing
 * waits; when that is spent too, the VM is marked faulted, the scheduler skips
 * it and the operator is notified. Never falls back to kin-worker hop.
 */
import fs from 'node:fs'
import {
  kernelFaults,
  rustKernelBusy,
  rustKernelHealth,
  rustKernelNeedsRestart,
  rustKernelProcessUp,
  rustKernelPaths,
} from './rust-kernel-client.mjs'
import {
  ensureRustKernel,
  dataplaneUsesCcNode,
  kernelCapacityOptions,
  kernelSlotsConverge,
  requestedCragSessionSlots,
  wrapHopInflight,
  wrapSlotCount,
  slotContainerName,
} from './rust-kernel-supervisor.mjs'
import { resolveInferenceEngine } from '../vm/slot-engine.mjs'
import { slotHost } from '../vm/slot-host.mjs'
import { dockerRequest } from '../cluster/docker-remote.mjs'
import { clusterManager, vmNodeId } from '../cluster/placement.mjs'
import { TIMEOUT_FAULT_PREFIX, vmTimeoutTracker } from '../pool/failover-runner.mjs'
import { clearStaleRuntimeMaintenanceHold, clearUnschedulable, getVm } from '../vm/vm-registry.mjs'
import path from 'node:path'
import { checkCragLicense } from '../vm/crag-license.mjs'
import { withCragRuntimeAdmission } from '../vm/slot-runtime-admission.mjs'
import { isRetiring } from '../vm/slot-retire.mjs'

/** A failed observation is not evidence of a dead container. Use the slot's own host, including KVM runners. */
export async function observeWatchdogContainer(
  vm,
  { hostFor = slotHost, request = dockerRequest, timeoutMs = 1500 } = {},
) {
  let timer
  try {
    const host = hostFor(vm)
    const name = slotContainerName({ vm })
    if (!name) return { state: 'unknown' }
    const observation = Promise.resolve().then(async () => {
      if (typeof host.observe === 'function') return host.observe(vm)
      const res = await request(host.dockerApi(), {
        path: `/containers/${encodeURIComponent(name)}/json`,
        timeoutMs,
      })
      if (res.status === 404) return { state: 'missing' }
      if (res.status !== 200) return { state: 'unknown' }
      const container = JSON.parse(res.body.toString('utf8'))
      const state = container?.State
      if (state?.Paused === true || state?.Status === 'paused') return { state: 'paused' }
      if (state?.Restarting === true || state?.Status === 'restarting') return { state: 'restarting' }
      if (state?.Running === true) return { state: 'running' }
      if (state?.Running === false && ['created', 'exited', 'dead'].includes(state.Status)) {
        return { state: 'stopped', restartDisabled: container.HostConfig?.RestartPolicy?.Name === 'no' }
      }
      return { state: 'unknown' }
    })
    // Covers connector/SSH setup too, before dockerRequest's own HTTP timeout starts.
    return await Promise.race([
      observation,
      new Promise((resolve) => {
        timer = setTimeout(() => resolve({ state: 'unknown' }), timeoutMs)
      }),
    ])
  } catch {
    return { state: 'unknown' }
  } finally {
    clearTimeout(timer)
  }
}

export const DEFAULT_KERNEL_WATCHDOG = Object.freeze({
  enabled: true,
  interval_sec: 20,
  timeout_ms: 15_000,
  // Wait before each recovery attempt, including the first one.
  restart_backoff_sec: Object.freeze([60, 300, 900]),
  restart_window_sec: 3600,
})

function clampInt(value, min, max, fallback) {
  const n = Number(value)
  if (!Number.isFinite(n) || n <= 0) return fallback
  return Math.min(max, Math.max(min, Math.round(n)))
}

export function normalizeKernelWatchdogConfig(raw = {}) {
  const backoff = Array.isArray(raw.restart_backoff_sec)
    ? raw.restart_backoff_sec.map((sec) => clampInt(sec, 10, 86_400, 0)).filter((sec) => sec > 0)
    : []
  return {
    enabled: raw.enabled !== false,
    interval_sec: clampInt(raw.interval_sec, 5, 300, DEFAULT_KERNEL_WATCHDOG.interval_sec),
    timeout_ms: clampInt(raw.timeout_ms, 3000, 60_000, DEFAULT_KERNEL_WATCHDOG.timeout_ms),
    restart_backoff_sec: backoff.length ? backoff : [...DEFAULT_KERNEL_WATCHDOG.restart_backoff_sec],
    restart_window_sec: clampInt(raw.restart_window_sec, 60, 86_400, DEFAULT_KERNEL_WATCHDOG.restart_window_sec),
    // fault 后保留低频重试的间隔；0 = 维持旧行为（fault 后永久跳过，等人工恢复）。
    fault_retry_sec: raw.fault_retry_sec === 0 ? 0 : clampInt(raw.fault_retry_sec, 60, 86_400, 3600),
  }
}

const HARD_DOWN = new Set(['stopped', 'dead', 'error', 'disabled'])

export function isKernelWatchdogTarget(vm, routing = {}) {
  if (!vm?.id) return false
  if (vm.migration_pending || ['running', 'needs_attention'].includes(vm.slot_migration?.status)) return false
  if (HARD_DOWN.has(String(vm.status || '').toLowerCase())) return false
  // Effective engine, not the slot's own fields: panel-created slots omit
  // inference_engine and inherit routing.inference.engine (usually rust).
  return resolveInferenceEngine(vm, routing) === 'rust'
}

/** Remote node probes cross an SSH relay; allow transport jitter beyond the previous 3s probe timeout. */
export const NODE_SLOT_HEALTH_TIMEOUT_MS = 8000

// A lock younger than this may still belong to a start / panel action in
// flight; only stale leftovers are lifted automatically.
const STALE_RUNTIME_LOCK_MS = 10 * 60_000
export const NODE_SLOT_FAILURES_BEFORE_RESTART = 3

function clusterRelayPaths(nodeId, vmId) {
  return clusterManager().slotRelayPaths(nodeId, vmId)
}

/**
 * A node slot's kernel is reached only through its local relay; the vms/<id>/run
 * path never holds a socket there. Null when the relay is not listening: that is
 * a bridge fault for healBridges, never evidence that the remote kernel is dead.
 */
export function watchdogProbeVm(vm, { relayPaths = clusterRelayPaths, exists = fs.existsSync } = {}) {
  const nodeId = vmNodeId(vm)
  if (!nodeId) return vm
  let relays
  try {
    relays = relayPaths(nodeId, vm.id)
  } catch {
    return null
  }
  if (!relays?.kernel || !exists(relays.kernel)) return null
  return {
    ...vm,
    runtime: { ...(vm.runtime || {}), kernel_socket: relays.kernel, worker_socket: relays.worker },
  }
}

export function kernelSlotMismatch(exec, health, routing) {
  const configPath = rustKernelPaths(exec).configPath
  if (!configPath) return false
  const requested = routing?.inference ? requestedCragSessionSlots(exec.vm, routing) : undefined
  const capacityOptions = kernelCapacityOptions(exec, exec.vm, health)
  return kernelSlotsConverge(configPath, health, wrapSlotCount(exec.vm, routing, capacityOptions), requested)
}

/**
 * CRAG V5.1 locks its PrincipalController to the first loaded account_uuid.
 * When vm.json holds a different account_uuid than the running kernel reports,
 * every request on that slot fails with 409 principal_identity_drift until restart.
 */
export function rustKernelPrincipalDrifted(vm, health) {
  if (!rustKernelProcessUp(health)) return false
  const expected = String(vm?.claude?.account_uuid || vm?.account_uuid || '')
    .trim()
    .toLowerCase()
  const locked = String(health?.principal_account_uuid || health?.principal?.principal_account_uuid || '')
    .trim()
    .toLowerCase()
  if (!expected || !locked) return false
  return expected !== locked
}

export function createKernelWatchdog({
  config: initial = {},
  listTargets,
  getRouting = null,
  homeDirFor,
  ensure = ensureRustKernel,
  health = rustKernelHealth,
  observeRuntime = observeWatchdogContainer,
  onFault = null,
  revive = null,
  healBridges = null,
  probeVm = watchdogProbeVm,
  now = () => Date.now(),
} = {}) {
  let config = normalizeKernelWatchdogConfig(initial)
  let timer = null
  let running = false
  let inTick = false
  // vmId -> { attempts: [ms], nextAt }
  const restarts = new Map()
  // fault-retry：vmId -> faulted 槽下次允许低频重试的时刻（ms）。健康恢复或 reset() 时清除。
  const faultRetryAt = new Map()
  // Remote transport failures can be relay/gate jitter, not a dead kernel.
  const nodeProbeFailures = new Map()
  // VMs under an operator power cycle: the watchdog must not restart them mid-cycle.
  const held = new Map()
  // vmId -> this tick's pending check/restart, so hold() can wait for it to settle.
  const inflight = new Map()
  let healingBridges = false

  function healBridgesOffPath(vms) {
    if (typeof healBridges !== 'function' || healingBridges) return
    healingBridges = true
    Promise.resolve()
      .then(() => healBridges(vms))
      .catch((error) => console.warn(`[kernel-watchdog] bridge heal failed: ${error?.message || error}`))
      .finally(() => {
        healingBridges = false
      })
  }

  function restartBudget(vm, reason, at) {
    if (kernelFaults.has(vm.id)) {
      // fault 后不再永久死锁：按 fault_retry_sec 保留低频重试预算，让暂态故障
      // （升级窗口、传输抖动、带宽拥塞）耗尽 backoff 后仍可自愈；一旦健康恢复，
      // checkVm 的 kernelFaults.delete 分支会清 fault 并重置预算。真死的槽每小时
      // 也只多试一次，不会风暴。fault_retry_sec=0 时维持旧行为（永久跳过）。
      const retryMs = config.fault_retry_sec * 1000
      if (retryMs <= 0) return false
      const next = faultRetryAt.get(vm.id) || 0
      if (at < next) return false
      if (!restarts.has(vm.id)) restarts.set(vm.id, { attempts: [], nextAt: at })
      faultRetryAt.set(vm.id, at + retryMs)
      return true
    }
    const state = restarts.get(vm.id) || { attempts: [], nextAt: at + config.restart_backoff_sec[0] * 1000 }
    state.attempts = state.attempts.filter((t) => at - t < config.restart_window_sec * 1000)
    restarts.set(vm.id, state)
    if (at < state.nextAt) return false
    const backoff = config.restart_backoff_sec
    if (state.attempts.length >= backoff.length) {
      const fault = `kernel unhealthy after ${state.attempts.length} recovery attempts: ${reason}`
      kernelFaults.set(vm.id, fault)
      // fault 确立时刻即低频重试的冷却起点：下一个重试窗口从现在起算，避免
      // 刚耗尽 backoff 又立刻多试一次（等于把 backoff 轮数悄悄 +1）。
      faultRetryAt.set(vm.id, at + config.fault_retry_sec * 1000)
      console.error(`[kernel-watchdog] ${vm.id} faulted; scheduling skips it: ${fault}`)
      if (typeof onFault === 'function') {
        try {
          onFault(vm, fault)
        } catch (error) {
          console.warn(`[kernel-watchdog] fault notify failed: ${error?.message || error}`)
        }
      }
      return false
    }
    return true
  }

  function recordRestart(vm, at) {
    const state = restarts.get(vm.id)
    if (!state) return
    state.attempts.push(at)
    const nextDelay = config.restart_backoff_sec[state.attempts.length] ?? config.interval_sec
    state.nextAt = at + nextDelay * 1000
  }

  /** One VM's check. `held` is re-read after every await: an operator cycle may start mid-check. */
  async function reviveDownContainer(vm, state, admit) {
    if (vm.status !== 'running' || typeof revive !== 'function') return
    if (!restartBudget(vm, `container ${state}`, now())) return
    const revived = await admit(async () => {
      recordRestart(vm, now())
      return revive(vm)
    })
    if (revived && !revived.ok) console.warn(`[kernel-watchdog] ${vm.id} boot failed: ${revived.error || revived.code}`)
  }

  async function checkVm(vm, routing) {
    const home = typeof homeDirFor === 'function' ? homeDirFor(vm) : null
    const root = home ? path.resolve(home, '../../..') : ''
    const licensed = checkCragLicense(root, vm, routing)
    if (!licensed.ok) return // Activation, not container recovery, repairs licensing failures.
    const admit = (run) =>
      withCragRuntimeAdmission(vm, root, { routing, action: 'recovery' }, () => {
        if (!held.has(vm.id)) return run()
      })
    const probed = probeVm(vm)
    if (!probed) {
      // The kernel cannot be probed without its relay; only a container that is really down is revived.
      const observed = await observeRuntime(vm)
      if (held.has(vm.id) || !['missing', 'stopped', 'restarting'].includes(observed?.state)) return
      return reviveDownContainer(vm, observed.state, admit)
    }
    const exec = {
      vmId: vm.id,
      vm: probed,
      homeDir: home,
    }
    const current = await health(exec, { timeoutMs: vmNodeId(vm) ? NODE_SLOT_HEALTH_TIMEOUT_MS : 800 })
    if (held.has(vm.id)) return
    if (vmNodeId(vm) && !rustKernelProcessUp(current) && current?.healthy !== false) {
      const failures = (nodeProbeFailures.get(vm.id) || 0) + 1
      nodeProbeFailures.set(vm.id, failures)
      if (failures < NODE_SLOT_FAILURES_BEFORE_RESTART) return
    } else {
      nodeProbeFailures.delete(vm.id)
    }
    // The cc dataplane's worker is cc-node. Restarting a live kernel SIGKILLs it.
    if (dataplaneUsesCcNode(exec) && rustKernelProcessUp(current)) return
    let freshVm = vm
    let principalDrift = rustKernelPrincipalDrifted(vm, current)
    if (principalDrift && home && path.resolve(home, '..').endsWith(path.join('/vms', vm.id))) {
      const latest = getVm(path.resolve(home, '../../..'), vm.id)
      if (latest) {
        freshVm = latest
        principalDrift = rustKernelPrincipalDrifted(freshVm, current)
      }
    }
    if (!rustKernelNeedsRestart(current) && !principalDrift) {
      // A start that timed out on a flaky node link leaves runtime_start_failed
      // behind while the container itself never died; a healthy kernel proves the
      // leftover wrong. Lift only that lock, only once it is stale, so a start or
      // panel action in flight keeps its own bookkeeping.
      const lockedAt = Date.parse(vm.unschedulable?.at || '') || 0
      if (
        vm.unschedulable?.reason === 'runtime_start_failed' &&
        lockedAt > 0 &&
        now() - lockedAt >= STALE_RUNTIME_LOCK_MS &&
        home &&
        path.resolve(home, '..').endsWith(path.join('/vms', vm.id))
      ) {
        const cleared = clearUnschedulable(path.resolve(home, '../../..'), vm.id, {
          by: 'runtime_recovered',
          only: ['runtime_start_failed'],
        })
        if (cleared) {
          console.warn(`[kernel-watchdog] ${vm.id} kernel healthy; stale runtime_start_failed lifted`)
          vm.unschedulable = null
        }
      }
      // A control-plane restart can kill a withSlotMaintenance cutover mid-flight
      // and leak its operation-scoped hold onto a healthy slot. Live cutovers keep
      // the watchdog held off (withSlotMaintenance calls watchdog.hold), so a stale
      // slot-runtime: hold visible here belongs to an operation that is gone.
      const heldAt = Date.parse(vm.schedule_hold?.at || '') || 0
      if (
        vm.schedule_hold?.reason === 'maintenance' &&
        String(vm.schedule_hold?.detail?.tag || '').startsWith('slot-runtime:') &&
        heldAt > 0 &&
        now() - heldAt >= STALE_RUNTIME_LOCK_MS &&
        home &&
        path.resolve(home, '..').endsWith(path.join('/vms', vm.id))
      ) {
        const lifted = clearStaleRuntimeMaintenanceHold(path.resolve(home, '../../..'), vm.id, {
          tag: vm.schedule_hold.detail.tag,
          minAgeMs: STALE_RUNTIME_LOCK_MS,
          now: now(),
        })
        if (lifted) {
          console.warn(`[kernel-watchdog] ${vm.id} kernel healthy; stale slot-runtime maintenance hold lifted`)
          vm.schedule_hold = null
        }
      }
      // Healthy again after a fault means someone fixed it: start a fresh budget.
      // Plain recovery keeps past attempts so a crash loop stays bounded by the window.
      // A healthy process says nothing about inference that keeps hanging: a
      // repeat timeout trip stays faulted until its hold runs out.
      const timeoutHeld =
        String(kernelFaults.get(vm.id) || '').startsWith(TIMEOUT_FAULT_PREFIX) &&
        (vmTimeoutTracker?.faultHoldUntil?.(vm.id, now()) || 0) > now()
      if (!timeoutHeld && kernelFaults.delete(vm.id)) {
        restarts.delete(vm.id)
        faultRetryAt.delete(vm.id)
        vmTimeoutTracker?.reset?.(vm.id)
      }
      // Config convergence, not a failure: outside the restart budget.
      if (kernelSlotMismatch(exec, current, routing)) {
        const observed = await observeRuntime(vm)
        if (!held.has(vm.id) && observed?.state === 'running')
          await admit(() => ensure(exec, { timeoutMs: config.timeout_ms }))
      }
      return
    }
    if (principalDrift && !rustKernelNeedsRestart(current)) {
      const activeJobs =
        wrapHopInflight(exec) +
        Number(current?.active || 0) +
        Number(current?.waiting || 0) +
        Number(current?.active_requests || 0)
      if (rustKernelBusy(current) || activeJobs > 0) return
    }
    const reason = principalDrift
      ? `principal_identity_drift (locked=${current?.principal_account_uuid || current?.principal?.principal_account_uuid || 'unknown'} expected=${freshVm?.claude?.account_uuid || freshVm?.account_uuid || 'unknown'})`
      : current?.unhealthy_reason || current?.error || 'kernel process down'
    const observed = await observeRuntime(freshVm)
    if (held.has(vm.id)) return
    // Permission/transport failures and deliberately paused containers never authorize recovery.
    if (!['running', 'missing', 'stopped', 'restarting'].includes(observed?.state)) return
    if (observed.state !== 'running') return reviveDownContainer(freshVm, observed.state, admit)
    const attemptAt = now()
    if (!restartBudget(freshVm, reason, attemptAt)) return
    const interrupted = await admit(() => restartKernel(freshVm, exec, reason, { force: principalDrift }))
    if (interrupted?.ok === false)
      console.warn(`[kernel-watchdog] ${vm.id} recovery refused: ${interrupted.error || interrupted.code}`)
  }

  async function restartKernel(vm, exec, reason, { force = false } = {}) {
    let result
    try {
      result = await ensure(exec, {
        timeoutMs: config.timeout_ms,
        healthTimeoutMs: vmNodeId(vm) ? NODE_SLOT_HEALTH_TIMEOUT_MS : 800,
        ...(force ? { force: true } : {}),
      })
    } catch (error) {
      recordRestart(vm, now())
      throw error
    }
    const resultAt = now()
    if (result?.reason === 'already_up' || result?.reason === 'busy') {
      nodeProbeFailures.delete(vm.id)
      const state = restarts.get(vm.id)
      if (state) state.nextAt = resultAt + config.interval_sec * 1000
      return
    }
    recordRestart(vm, resultAt)
    console.warn(`[kernel-watchdog] ${vm.id} recovery attempt: ${reason}`)
    if (held.has(vm.id)) return
    // The container itself is gone or exited: a kernel restart cannot help, a full boot can.
    if (result?.reason === 'container_unavailable' && typeof revive === 'function' && vm.status === 'running') {
      // The container may disappear during ensure; do not mistake a daemon/permission error for absence.
      const latest = await observeRuntime(vm)
      if (held.has(vm.id) || !['missing', 'stopped', 'restarting'].includes(latest?.state)) return
      console.warn(`[kernel-watchdog] ${vm.id} container unavailable; booting slot`)
      const revived = await revive(vm).catch((error) => ({ ok: false, error: error?.message || String(error) }))
      if (!revived?.ok) console.warn(`[kernel-watchdog] ${vm.id} boot failed: ${revived?.error || revived?.code}`)
    }
  }

  async function tick() {
    if (inTick || !config.enabled) return
    inTick = true
    try {
      // A slot being retired is held through its persisted record,
      // so the other color or a restarted process never revives it mid-teardown.
      const vms = (typeof listTargets === 'function' ? listTargets() || [] : []).filter(
        (vm) => !held.has(vm?.id) && !isRetiring(vm),
      )
      // Bridges (kin-egress, cluster relays) are cheap host helpers, not containers: outside the restart budget.
      healBridgesOffPath(vms)
      // Panel can change routing.inference.engine without restarting this process.
      const routing = typeof getRouting === 'function' ? getRouting() || {} : {}
      for (const vm of vms) {
        if (held.has(vm.id)) continue
        if (!isKernelWatchdogTarget(vm, routing)) continue
        const work = checkVm(vm, routing)
        inflight.set(vm.id, work)
        try {
          await work
        } catch {
          // One failed probe/recovery must not starve later slots or reject an interval's promise.
          console.warn(`[kernel-watchdog] ${vm.id} check failed; skipping this tick`)
        } finally {
          if (inflight.get(vm.id) === work) inflight.delete(vm.id)
        }
      }
    } catch {
      console.warn('[kernel-watchdog] tick failed; retrying at the next interval')
    } finally {
      inTick = false
    }
  }

  return {
    setConfig(next) {
      config = normalizeKernelWatchdogConfig(next || {})
    },
    start({ immediate = true } = {}) {
      if (running) return
      running = true
      if (immediate) void tick()
      timer = setInterval(() => void tick(), config.interval_sec * 1000)
      timer.unref?.()
    },
    stop() {
      running = false
      clearInterval(timer)
      timer = null
    },
    tick,
    ownerKeyedHolds: true,
    isHeld(vmId) {
      return held.has(vmId)
    },
    /** Keep the watchdog off a VM; resolves once any check/restart already running for it has settled. */
    hold(vmId, owner = 'legacy') {
      let owners = held.get(vmId)
      if (!owners) {
        owners = new Set()
        held.set(vmId, owners)
      }
      owners.add(owner)
      const pending = inflight.get(vmId)
      if (!pending) return Promise.resolve()
      return pending.then(
        () => {},
        () => {},
      )
    },
    release(vmId, owner = 'legacy') {
      const owners = held.get(vmId)
      owners?.delete(owner)
      if (owners?.size === 0) held.delete(vmId)
    },
    /** Every slot id the watchdog keeps state for (the reconciler's C2 check). */
    trackedIds() {
      return [
        ...new Set([
          ...held.keys(),
          ...kernelFaults.keys(),
          ...restarts.keys(),
          ...faultRetryAt.keys(),
          ...nodeProbeFailures.keys(),
        ]),
      ]
    },
    /** A retired slot leaves no per-id state behind: a later slot with the same id starts clean. */
    forget(vmId) {
      held.delete(vmId)
      kernelFaults.delete(vmId)
      restarts.delete(vmId)
      faultRetryAt.delete(vmId)
      nodeProbeFailures.delete(vmId)
      vmTimeoutTracker?.reset?.(vmId)
    },
    /** Operator recovery: drop the L5 fault and spent budget so the next failure starts fresh. */
    reset(vmId) {
      const faulted = kernelFaults.delete(vmId)
      restarts.delete(vmId)
      faultRetryAt.delete(vmId)
      vmTimeoutTracker?.reset?.(vmId)
      return { faulted }
    },
    restartsInWindow(vmId) {
      const state = restarts.get(vmId)
      if (!state) return 0
      const at = now()
      return state.attempts.filter((t) => at - t < config.restart_window_sec * 1000).length
    },
  }
}
