/**
 * Host-side slot lifecycle. Docker and KVM share slotHost(vm); guest identity
 * / SOCKS / TLS stay inside the rust kernel and must not branch here.
 */
import fs from 'node:fs'
import path from 'node:path'
import {
  ensureRustKernel,
  kernelBinPath,
  restartRustKernel,
  writeKernelConfig,
} from '../transport/rust-kernel-supervisor.mjs'
import {
  ensureCodexKernel,
  stopCodexKernel,
  stopCodexKernelAndWait,
  writeCodexKernelConfig,
} from '../transport/codex-kernel-supervisor.mjs'
import {
  RUNTIME_HOST,
  runtimeKind,
  isHostCodexSlot,
  isHostRuntime,
  isKvmRuntime,
  usesHostCodexRuntime,
} from './runtime-kind.mjs'
import { getVm, listVms, isCodexVm, persistVmRuntime } from './vm-registry.mjs'
import { resolveCragKernelVersion, resolveInferenceEngine, resolveKernelDataplane } from './slot-engine.mjs'
import {
  containerHasKernelMount,
  containerName,
  inspectContainer,
  inspectInstalledCragEntry,
  startVmRuntime,
  reloadSlotWorker,
  resolveSlotRouting,
} from './vm-runtime.mjs'
import { inspectWrapCliDir, materializeSlotDataplane, materializeWrapCli, wrapCliHomeDir } from './wrap-cli-runtime.mjs'
import { isLocalEgressProxy } from './egress.mjs'
import { vmNodeId } from '../cluster/placement.mjs'
import { hostProxyUrlForVm, slotHost } from './slot-host.mjs'
import { checkCragLicense } from './crag-license.mjs'
import { withCragRuntimeAdmission } from './slot-runtime-admission.mjs'
import {
  destroySlotDesktop,
  followSlotDesktop,
  removeMigratedDesktopProfile,
  stopSlotDesktop,
} from './slot-desktop.mjs'

export { runtimeKind, isHostRuntime, isHostCodexSlot, usesHostCodexRuntime }

function unsupportedOnHost(action) {
  return { ok: false, code: 'remote_unsupported', error: `集群节点上的槽位不支持：${action}` }
}

export function startSlot(vm, projectRoot, opts = {}) {
  return slotHost(vm).start(vm, projectRoot, opts)
}

/**
 * A node slot's sockets are relay paths that the local vms/<id>/run fallback cannot
 * rebuild, so the record must carry them. Callers that only patch status after
 * start (create, import, recreate) would otherwise leave runtime as {type}.
 */
function persistNodeRuntime(vm, projectRoot, boot) {
  if (vmNodeId(vm) && boot?.runtime) persistVmRuntime(projectRoot, vm.id, boot.runtime)
}

export async function startSlotReady(vm, projectRoot, opts = {}) {
  const routing = resolveSlotRouting(projectRoot, opts.routing)
  return withCragRuntimeAdmission(
    vm,
    projectRoot,
    { routing, action: 'start', bindSubscription: opts.bindSubscription === true },
    () => startSlotReadyAdmitted(vm, projectRoot, { ...opts, routing }),
  )
}

async function startSlotReadyAdmitted(vm, projectRoot, opts) {
  const codex = isCodexVm(vm)
  if (usesHostCodexRuntime(vm)) {
    const kernel = await ensureSlotInferenceRuntime(vm, projectRoot, opts)
    if (!kernel.ok) return kernel
    const runtime = isHostRuntime(vm)
      ? { ...(vm.runtime || {}), type: RUNTIME_HOST, stopped: false }
      : vm.runtime || { type: RUNTIME_HOST, stopped: false }
    return {
      ok: true,
      engine: 'codex',
      host: true,
      action: kernel.skipped ? 'host-ready' : 'started',
      runtime,
      kernel,
    }
  }
  if (codex && !slotHost(vm).supports('codex')) return unsupportedOnHost('codex')
  const boot = await (opts.ops?.startSlot || startSlot)(vm, projectRoot, opts)
  if (!boot?.ok) return boot
  persistNodeRuntime(vm, projectRoot, boot)
  followSlotDesktop(getVm(projectRoot, vm.id) || vm)
  if (codex) {
    const kernel = await ensureSlotInferenceRuntime(vm, projectRoot, opts)
    if (!kernel.ok) return kernel
    return { ok: true, engine: 'codex', docker: boot, kernel }
  }
  return attachInferenceRuntime(boot, vm, projectRoot, opts)
}

export async function stopSlot(vm, opts = {}) {
  if (isCodexVm(vm)) {
    await (opts?.ops?.stopCodexKernel || stopCodexKernel)(vm.id)
    if (isHostRuntime(vm)) {
      return {
        ok: true,
        action: 'stopped',
        host: true,
        runtime: { ...(vm.runtime || {}), type: RUNTIME_HOST, pid: null, stopped: true },
      }
    }
  }
  if (vm?.desktop?.enabled === true) await quietDesktop(vm, stopSlotDesktop)
  return slotHost(vm).stop(vm, opts)
}

/** Destroy the slot container. Used only by explicit reset / delete. */
export async function destroySlot(vm, opts) {
  if (isCodexVm(vm)) {
    await (opts?.ops?.stopCodexKernel || stopCodexKernel)(vm.id)
    if (isHostRuntime(vm)) {
      // Same best-effort contract as the docker path below: an unreachable
      // engine or a still-mounted profile volume must not fail the teardown
      // (`removeVolume` throws on anything but 204/404).
      if (vm.runtime?.migrated_from === 'docker' && vm.runtime.desktop_profile) {
        await quietDesktop(vm, opts?.ops?.removeMigratedDesktopProfile || removeMigratedDesktopProfile)
      }
      const runtime = {
        ...(vm.runtime || {}),
        type: RUNTIME_HOST,
        pid: null,
        ip: null,
        stopped: true,
        removed: true,
      }
      vm.runtime = runtime
      return { ok: true, action: 'absent', host: true, teardownConfirmed: true, runtime }
    }
  }
  // Any slot that ever had a desktop may still own its browser-profile volume.
  if (vm?.desktop) await quietDesktop(vm, destroySlotDesktop)
  return slotHost(vm).destroy(vm, opts)
}

/** The desktop companion is best-effort: its cleanup never blocks a slot stop / destroy. */
async function quietDesktop(vm, fn) {
  try {
    await fn(vm)
  } catch (e) {
    console.warn('[slot-desktop]', vm?.id, e?.message || e)
  }
}

/** Reload guest worker so a new bind-mounted / virtiofs binary is picked up. Recreate only when the bound egress network moved; otherwise never docker rm. */
export async function reloadSlot(vm, projectRoot, opts = {}) {
  return slotHost(vm).reload(vm, projectRoot, opts)
}

export async function reloadSlotReady(vm, projectRoot, opts = {}) {
  const routing = resolveSlotRouting(projectRoot, opts.routing)
  return withCragRuntimeAdmission(vm, projectRoot, { routing, action: 'reload' }, () =>
    reloadSlotReadyAdmitted(vm, projectRoot, { ...opts, routing }),
  )
}

async function reloadSlotReadyAdmitted(vm, projectRoot, opts) {
  if (usesHostCodexRuntime(vm)) {
    const stop = opts.ops?.stopCodexKernelAndWait || stopCodexKernelAndWait
    const stopped = await stop(slotExec(projectRoot, vm))
    if (!stopped.ok) {
      return {
        ok: false,
        code: 'codex_kernel_reload_failed',
        error: `Codex kernel reload failed (${stopped.reason || 'stop_failed'})`,
      }
    }
    const kernel = await ensureSlotInferenceRuntime(vm, projectRoot, opts)
    const runtime = isHostRuntime(vm)
      ? { ...(vm.runtime || {}), type: RUNTIME_HOST, stopped: false }
      : vm.runtime || null
    if (kernel?.ok === false) {
      return {
        ok: false,
        host: true,
        action: 'reloaded',
        runtime,
        code: kernel.code,
        error: kernel.error,
        kernel,
        rust: kernel,
        rust_ok: false,
      }
    }
    return {
      ok: true,
      host: true,
      action: 'reloaded',
      engine: 'codex',
      runtime,
      kernel,
      rust: kernel,
      rust_ok: true,
    }
  }
  const boot = await (opts.ops?.reloadSlot || reloadSlot)(vm, projectRoot, opts)
  if (!boot?.ok) return boot
  persistVmRuntime(projectRoot, vm.id, boot.runtime)
  followSlotDesktop(getVm(projectRoot, vm.id) || vm)
  if (isCodexVm(vm)) {
    // The GPT container holds identity/egress; the actual inference process is
    // in the control plane. Reusing its health would keep the old proxy/client.
    const stop = opts.ops?.stopCodexKernelAndWait || stopCodexKernelAndWait
    const stopped = await stop(slotExec(projectRoot, vm))
    if (!stopped.ok) {
      return {
        ok: false,
        code: 'codex_kernel_reload_failed',
        error: `Codex kernel reload failed (${stopped.reason || 'stop_failed'})`,
      }
    }
  }
  const attached = await attachInferenceRuntime(boot, vm, projectRoot, opts)
  if (isCodexVm(vm) && attached.rust?.ok === false) {
    return { ...attached, ok: false, code: attached.rust.code, error: attached.rust.error }
  }
  return attached
}

/**
 * After Docker start/reload: if this slot resolves to rust and eager_start
 * is on, launch kin-kernel inside the container. Go-only slots skip.
 * Empty unused slots inherit rust from routing but must not bind a CONNECT
 * bridge or kernel.sock — that fights live wrap slots on host network.
 */
function slotHasCredential(vm, projectRoot) {
  if (vm?.has_token || vm?.claude?.has_access) return true
  if (!projectRoot || !vm?.id) return false
  const cred = path.join(projectRoot, 'vms', vm.id, 'cli-home', '.claude', 'credentials.json')
  try {
    return fs.statSync(cred).size > 8
  } catch {
    return false
  }
}

function wrapUsesSlotKernel(wrap) {
  return wrap?.ok === true && (wrap.glibc_shim === true || wrap.wrapper === true || wrap.kernel_bin === true)
}

export async function ensureSlotInferenceRuntime(vm, projectRoot, opts = {}) {
  const routing = resolveSlotRouting(projectRoot, opts.routing)
  return withCragRuntimeAdmission(vm, projectRoot, { routing, action: 'start' }, () =>
    ensureSlotInferenceRuntimeAdmitted(vm, projectRoot, { ...opts, routing }),
  )
}

async function ensureSlotInferenceRuntimeAdmitted(vm, projectRoot, opts) {
  const { routing } = opts
  const licensed = checkCragLicense(projectRoot, vm, routing)
  if (!licensed.ok) return licensed
  const eager = routing?.inference?.eager_start !== false
  if (isCodexVm(vm)) {
    if (!eager) return { ok: true, skipped: true, reason: 'eager_start_off', engine: 'codex' }
    const write = opts.ops?.writeCodexKernelConfig || writeCodexKernelConfig
    const start = opts.ops?.ensureCodexKernel || ensureCodexKernel
    const localExit = isLocalEgressProxy(vm?.proxy)
    // Local egress on this host is the deployment proxy (empty URL). A node
    // slot's local egress is the node's own route, reached through the
    // control-plane forwarder; an empty URL would leave from here instead.
    const proxyUrl = localExit && !vmNodeId(vm) ? '' : hostProxyUrlForVm(vm)
    write(projectRoot, vm, {
      proxyUrl,
      proxyRequired: !localExit || !!proxyUrl,
      routing,
    })
    const kernel = await start(slotExec(projectRoot, vm), { timeoutMs: opts.timeoutMs, projectRoot, routing })
    if (!kernel?.ok) {
      return {
        ok: false,
        code: kernel?.reason || 'codex_kernel_start_failed',
        error: kernel?.error || kernel?.reason || 'Codex kernel failed to start',
        engine: 'codex',
        kernel,
      }
    }
    return { ok: true, engine: 'codex', kernel }
  }
  if (!eager && opts.allowMissingCredential !== true) return { ok: true, skipped: true, reason: 'eager_start_off' }
  const engine = resolveInferenceEngine(vm, routing)
  if (engine !== 'rust') return { ok: true, skipped: true, reason: 'engine_not_rust', engine }
  if (opts.allowMissingCredential !== true && !slotHasCredential(vm, projectRoot)) {
    return { ok: true, skipped: true, reason: 'no_credential', engine: 'rust' }
  }
  // A baked slot image ships kernel and CLIs; there is no .kin to materialize or kernel to mount.
  // KVM bind-mounts payload at /opt/kin-guest, not /usr/local/bin/kin-kernel.
  if (!slotHost(vm).bakedKernel) {
    const dest = wrapCliHomeDir(projectRoot, vm.id)
    const dataplane = resolveKernelDataplane(vm, routing) || 'wrap'
    let wrap = dataplane === 'crag' ? null : inspectWrapCliDir(dest)
    if (dataplane === 'crag' && (opts.useInstalledCrag === true || vm.kernel_installation?.kernel === 'crag')) {
      wrap = inspectInstalledCragEntry(projectRoot, vm)
    } else if (!wrap?.ok) {
      wrap =
        dataplane === 'crag'
          ? materializeSlotDataplane(projectRoot, vm, dataplane, { routing })
          : (opts.ops?.materializeWrapCli || materializeWrapCli)(projectRoot, vm)
    }
    if (!wrap?.ok) {
      return {
        ok: false,
        code: wrap?.code || 'wrap_cli_missing',
        error: wrap?.error || 'wrap CLI is not installed in the slot home',
      }
    }
    if (!wrapUsesSlotKernel(wrap) && !isKvmRuntime(vm)) {
      const kernelBin = (opts.ops?.kernelBinPath || kernelBinPath)()
      const binaryError = kernelBinaryError(kernelBin)
      if (binaryError) return binaryError
      const name = containerName(vm.id)
      const hasMount = (opts.ops?.containerHasKernelMount || containerHasKernelMount)(name)
      if (!hasMount) {
        return {
          ok: false,
          code: 'kernel_mount_missing',
          error: 'Rust kernel binary is not mounted in the slot container',
        }
      }
    }
  }

  const exec = slotExec(projectRoot, vm)
  const start = opts.ops?.ensureRustKernel || ensureRustKernel
  const rust = await start(exec, {
    timeoutMs: opts.timeoutMs,
    allowMissingCredential: opts.allowMissingCredential === true,
    ...(opts.prepareGuestAppArmor === true ? { prepareGuestAppArmor: true } : {}),
  })
  if (!rust?.ok) {
    return {
      ok: false,
      code: rust?.reason === 'health_timeout' ? 'kernel_health_timeout' : 'kernel_start_failed',
      error: rust?.error || rust?.reason || 'Rust kernel failed to start',
      rust,
    }
  }
  return { ok: true, engine: 'rust', rust }
}

async function attachInferenceRuntime(boot, vm, projectRoot, opts = {}) {
  // Old overlays can auto-start a healthy core before their first native Claude launch fails.
  const prepareGuestAppArmor =
    isKvmRuntime(vm) &&
    ['started', 'created'].includes(boot.action) &&
    resolveKernelDataplane(vm, opts.routing || {}) === 'crag' &&
    resolveCragKernelVersion(vm, opts.routing || {}) === 'v2'
  const rust = await ensureSlotInferenceRuntime(vm, projectRoot, { ...opts, prepareGuestAppArmor })
  const engine = resolveInferenceEngine(vm, opts.routing || {})
  if (vm.runtime && typeof vm.runtime === 'object') vm.runtime.worker = engine
  return {
    ...boot,
    rust,
    rust_ok: rust?.ok !== false || rust?.skipped === true,
  }
}

export function slotExec(projectRoot, vm) {
  if (!projectRoot || !vm?.id) return null
  return {
    vmId: vm.id,
    accountId: vm.claude?.account_uuid || vm.id,
    vm,
    vmPath: path.join(projectRoot, 'vms', `${vm.id}.json`),
    projectRoot,
    homeDir: path.join(projectRoot, 'vms', vm.id, 'cli-home'),
    timezone: vm.timezone || 'UTC',
    locale: vm.locale || 'en_US.UTF-8',
    kernel: vm.kernel || null,
  }
}

function kernelBinaryError(bin) {
  if (!bin || !fs.existsSync(bin)) {
    return { ok: false, code: 'kernel_binary_missing', error: 'Rust kernel binary is not configured' }
  }
  try {
    fs.accessSync(bin, fs.constants.X_OK)
    return null
  } catch {
    return { ok: false, code: 'kernel_binary_not_executable', error: `Rust kernel binary is not executable: ${bin}` }
  }
}

/**
 * Reconcile one slot's actual in-container inference runtime. Persistence is
 * deliberately left to the caller so configuration is committed only after
 * the target runtime is healthy.
 */
export async function switchSlotInferenceEngine(vm, projectRoot, engine, { timeoutMs = 8000, ops = {} } = {}) {
  if (!vm?.id || !projectRoot) return { ok: false, code: 'vm_required', error: 'vm required' }
  if (!slotHost(vm).supports('engine_switch')) return unsupportedOnHost('engine_switch')
  if (isCodexVm(vm)) {
    return { ok: false, code: 'gpt_engine_forbidden', error: 'GPT slots do not use rust inference engines' }
  }
  if (engine === 'go') {
    return { ok: false, code: 'go_engine_disabled', error: 'Go HTTP forwarding is disabled' }
  }
  if (engine !== 'rust') {
    return { ok: false, code: 'invalid_inference_engine', error: 'inference engine must be rust' }
  }
  const routing = resolveSlotRouting(projectRoot, ops.routing)
  return withCragRuntimeAdmission(vm, projectRoot, { routing, action: 'switch' }, () =>
    switchSlotInferenceEngineAdmitted(vm, projectRoot, engine, { timeoutMs, ops: { ...ops, routing } }),
  )
}

async function switchSlotInferenceEngineAdmitted(vm, projectRoot, engine, { timeoutMs, ops }) {
  const inspect = ops.inspectContainer || inspectContainer
  const hasKernelMount = ops.containerHasKernelMount || containerHasKernelMount
  const start = ops.startVmRuntime || startVmRuntime
  const reload = ops.reloadSlotWorker || reloadSlotWorker
  const ensureRust = ops.ensureRustKernel || ensureRustKernel
  const kernelBin = (ops.kernelBinPath || kernelBinPath)()
  let wrap = null
  if (engine === 'rust') {
    const dataplane = resolveKernelDataplane(vm, ops.routing) || 'wrap'
    if (dataplane === 'crag' && vm.kernel_installation?.kernel === 'crag') {
      const licensed = checkCragLicense(projectRoot, vm, ops.routing)
      if (!licensed.ok) return licensed
      wrap = inspectInstalledCragEntry(projectRoot, vm)
    } else {
      wrap =
        dataplane === 'crag'
          ? materializeSlotDataplane(projectRoot, vm, dataplane, { routing: ops.routing })
          : (ops.materializeWrapCli || materializeWrapCli)(projectRoot, vm)
    }
    if (!wrap?.ok) {
      return {
        ok: false,
        code: wrap?.code || 'wrap_cli_missing',
        error: wrap?.error || 'wrap CLI is not installed in the slot home',
      }
    }
    if (!wrapUsesSlotKernel(wrap)) {
      const binaryError = kernelBinaryError(kernelBin)
      if (binaryError) return binaryError
    }
    const writeConfig = ops.writeKernelConfig || writeKernelConfig
    writeConfig(projectRoot, vm, { routing: ops.routing })
  }

  const name = containerName(vm.id)
  const existing = inspect(name)
  const needsKernelMount = engine === 'rust' && !!existing && !hasKernelMount(name) && !wrapUsesSlotKernel(wrap)
  const boot = needsKernelMount
    ? await start(vm, projectRoot, { recreate: true, routing: ops.routing })
    : await reload(vm, projectRoot, { routing: ops.routing })
  if (!boot?.ok) {
    return {
      ok: false,
      code: needsKernelMount ? 'kernel_mount_failed' : 'vm_runtime_failed',
      error: boot?.error || 'slot runtime failed',
    }
  }
  if (engine === 'rust' && !hasKernelMount(name) && !wrapUsesSlotKernel(wrap)) {
    return { ok: false, code: 'kernel_mount_missing', error: 'Rust kernel binary is not mounted in the slot container' }
  }

  const exec = slotExec(projectRoot, vm)
  const startRust = wrapUsesSlotKernel(wrap) ? ops.restartRustKernel || restartRustKernel : ensureRust
  const rust = await startRust(exec, { timeoutMs })
  if (!rust?.ok) {
    const code = rust?.reason === 'health_timeout' ? 'kernel_health_timeout' : 'kernel_start_failed'
    const rollback = await reload(vm, projectRoot, { routing: ops.routing })
    return {
      ok: false,
      code,
      error: rust?.error || rust?.reason || 'Rust kernel failed to start',
      rollback,
      runtime: {
        rust: { reachable: false, health: rust?.health || null },
      },
    }
  }
  return {
    ok: true,
    active_engine: 'rust',
    action: boot.action,
    runtime: {
      rust: { reachable: true, health: rust.health || null },
    },
  }
}

async function rollbackInferenceEngines(switched, projectRoot, engine, switchEngine) {
  const rollbacks = []
  for (let i = switched.length - 1; i >= 0; i -= 1) {
    const item = switched[i]
    rollbacks.push({ id: item.vm.id, result: await switchEngine(item.vm, projectRoot, engine) })
  }
  return rollbacks
}

/** Switch only VMs that inherit the global inference engine. */
export async function switchInheritedInferenceEngines({
  projectRoot,
  previousEngine,
  targetEngine,
  switchEngine = switchSlotInferenceEngine,
  commit = null,
}) {
  const inherited = listVms(projectRoot)
    .map(({ id }) => getVm(projectRoot, id))
    .filter(
      (vm) =>
        vm &&
        !isCodexVm(vm) &&
        slotHost(vm).supports('engine_switch') &&
        !Object.prototype.hasOwnProperty.call(vm, 'inference_engine'),
    )
  const switched = []
  for (const vm of inherited) {
    const result = await switchEngine(vm, projectRoot, targetEngine)
    if (result.ok) {
      switched.push({ vm, result })
      continue
    }
    return {
      ok: false,
      changed: true,
      code: result.code || 'default_engine_switch_failed',
      error: result.error || `failed to switch ${vm.id} to ${targetEngine}`,
      failed_vm: vm.id,
      rollbacks: await rollbackInferenceEngines(switched, projectRoot, previousEngine, switchEngine),
    }
  }
  const runtime = {
    ok: true,
    changed: true,
    previous_engine: previousEngine,
    target_engine: targetEngine,
    items: switched.map(({ vm, result }) => ({ id: vm.id, active_engine: result.active_engine })),
  }
  if (!commit) return runtime
  try {
    return { ...runtime, applied: await commit() }
  } catch (error) {
    return {
      ok: false,
      changed: true,
      code: 'routing_persist_failed',
      error: String(error?.message || error),
      rollbacks: await rollbackInferenceEngines(switched, projectRoot, previousEngine, switchEngine),
    }
  }
}
