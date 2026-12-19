/**
 * Real VM runtime: one Docker container per kin VM.
 * Mixed guest OS: Ubuntu 24.04 / Debian 12 / Arch / Fedora 41.
 * The slot joins the bound SOCKS5's transparent network; the worker
 * dials origin directly. Missing bound proxy refuses start.
 */
import { execFile, execFileSync } from 'node:child_process'
import crypto from 'node:crypto'
import fs from 'node:fs'
import path from 'node:path'
import { isDeepStrictEqual } from 'node:util'
import { slotHost } from './slot-host.mjs'
import { maxRequestBytes, readRoutingConfigFile, streamIdleTimeoutMs } from '../core/config.mjs'
import { US_TIMEZONES, validTimezone } from '../core/timezone.mjs'
import {
  runtimeKind,
  isHostRuntime,
  isKvmRuntime,
  usesHostCodexRuntime,
  RUNTIME_HOST,
  RUNTIME_KVM,
} from './runtime-kind.mjs'
import { isValidVmId, readJsonParsedCached, resolvePackagedBin } from './vm-file.mjs'
import { isCodexVm } from './vm-kind.mjs'
import { defaultSeedPolicy, isTelemetryEnabled } from '../protocol/seed-policy.mjs'
import { kernelBinPath, writeKernelConfig } from '../transport/rust-kernel-supervisor.mjs'
import {
  checkCragLicense,
  cragTargetIds,
  projectCragUniversalVm,
  readKvmSubscriptionMachineId,
} from './crag-license.mjs'
import { withCragRuntimeAdmission } from './slot-runtime-admission.mjs'
import { CRAG_HOST_MOUNT, cragSubscriptionPublicDirectory } from './crag-subscription-paths.mjs'
import { isNativeNodeVm } from '../cluster/placement.mjs'
import { workerPaths as transportWorkerPaths } from '../transport/go-worker-client.mjs'
import {
  activeCragManifestForSlot,
  assertCliHopAllowed,
  isNativeMultisessionSlot,
  NATIVE_MULTISESSION_PROFILE,
  resolveKernelDataplane,
  resolveCragKernelVersion,
  resolveOfficialCcInference,
  resolveSlotPersonaPreset,
} from './slot-engine.mjs'
import { profileForPreset } from '../identity/official-profiles.mjs'
import { ensureSlotClaudeOwnership, chownSlotRuntimeFile, replaceSlotOwnedFile } from '../oauth/oauth-credentials.mjs'
import {
  cragSlotArch,
  cragV2KernelWrapperScript,
  installedCragV2Root,
  materializeResolvedKernel,
  resolveSharedStoreClaudeCurrentBin,
  resolveSharedStoreCragCurrentDir,
  sharedStoreCragWouldChange,
  syncSharedStoreCrag,
} from './wrap-cli-runtime.mjs'
import { ensureGuestMachineIdFile } from '../identity/workstation-fingerprint.mjs'
import {
  ensureDockerSlotPasswdFiles,
  ensureSlotComputer,
  rememberComputer,
  slotComputerRuntimeEtcDir,
  syncSlotIdentityTimezoneAndPreset,
} from '../identity/slot-computer.mjs'
import { isCustomSlotUser, slotClaudeDir, slotGuestUidGid, slotHome, slotUser } from './slot-identity.mjs'
import { coerceRfc4122Uuid } from '../identity/rfc4122-uuid.mjs'
import {
  boundProxyUrl,
  ensureProxyEgress,
  ensureSharedEgressForVm,
  isLocalEgressProxy,
  releaseSharedIp,
  slotNetworkArgs,
  slotNetworkForVm,
} from './egress.mjs'
import { isSharedModeVm, sharedNodeIdForVm } from './shared-egress.mjs'
import { socksProxyEndpoint } from './socks-address.mjs'
import { assertProxyAllowed } from './proxy-policy.mjs'
import { toHostPath } from './host-path.mjs'
import { fileURLToPath } from 'node:url'
import {
  OS_CATALOG,
  OS_ORDER,
  imageForKernel,
  buildDirForKernel,
  kvmImageForKernel,
  KVM_BUILD_DIR,
  normalizeOsKernel,
} from './os-catalog.mjs'
import { slotMemory, slotDockerCpus, memoryMiB } from './machine-spec.mjs'
import { isHeadlessBridgeSlot, slotCreationLimits } from './slot-capacity.mjs'
import {
  checkSharedStorePath,
  CUSTOM_OS_ASSETS_GUEST_DIR,
  CUSTOM_OS_BRIDGE_TMPFS_DIR,
  CUSTOM_OS_BRIDGE_TMPFS_OPTS,
  CUSTOM_OS_EROFS_FILENAME,
  CUSTOM_OS_MANAGED_SETTINGS_D,
  CUSTOM_OS_STORE_GUEST_DIR,
  DEFAULT_KVM_AGENT_VSOCK_PORT,
  DEFAULT_KVM_STORE_MODE,
  DEFAULT_KVM_VSOCK_PORT,
  KVM_KERNEL_TRACK_CUSTOM,
  KVM_MODE_CUSTOM_EROFS,
  dockerLxcfsMountArgs,
  isCragDebian13Kernel,
  isCustomKvmMode,
  isCustomOsSlot,
  isVhostVsockUsable,
  resolveHostCragDebian13OsDir,
  resolveHostSharedStoreDir,
  resolveKvmKernelAssets,
  resolveKvmKernelTrack,
  verifyKvmKernelTrackFiles,
} from './custom-os-runtime.mjs'
import { allocateCid, attachCidOwnerPid, claimExistingCid, releaseCid } from './kvm-vsock-cid.mjs'
import { ensureSlotAgentToken, readSlotAgentToken, syncCustomKvmSlotFiles } from './kvm-slot-agent-client.mjs'
import {
  ensureKvmMachineRecord,
  kvmContainerDiskDrift,
  kvmContainerEnvIncomplete,
  kvmMachineFields,
  readDockerContainerEnv,
} from './kvm-machine.mjs'
import { probeLocalKvm } from './kvm-host.mjs'
import { slotExecArgv } from './slot-exec.mjs'
import { isDockerInspectNotFound } from './docker-container.mjs'
import { kernelCpuCommand, usesKernelCpuLimit } from './kernel-cpu.mjs'
import { kvmCragAppArmorCommand } from './kvm-crag-apparmor.mjs'
import { publishKvmCragLicense } from './kvm-crag-license.mjs'
import { clearKvmCragSubscription, kvmCragSubscriptionStatusCommand } from './kvm-crag-subscription.mjs'

export const RUNTIME = 'docker'
const WORKER_BIN = resolvePackagedBin('kin-worker', {
  envVars: ['KIN_WORKER_BIN'],
  includeRepoRoot: false,
})
const GID = String(process.env.KIN_VM_GID || 987)
const UID_BASE = Number(process.env.KIN_VM_UID_BASE || 10000)
const KVM_MEMORY_OVERHEAD_MIB = 512
const NET = process.env.KIN_VM_NETWORK || 'bridge'
const PUBLIC_IP = process.env.PUBLIC_HOST || '166.88.96.199'
const MODULE_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..', '..', '..', '..')
const CRAG_V2_SECCOMP_PATH = fileURLToPath(new URL('./crag-v2-seccomp.json', import.meta.url))
const CRAG_V2_SECCOMP = JSON.parse(fs.readFileSync(CRAG_V2_SECCOMP_PATH, 'utf8'))
const KVM_VSOCK_SECCOMP_PATH = fileURLToPath(new URL('./kvm-vsock-seccomp.json', import.meta.url))
const KVM_VSOCK_SECCOMP = JSON.parse(fs.readFileSync(KVM_VSOCK_SECCOMP_PATH, 'utf8'))
function apparmorUserNamespaceRestricted() {
  try {
    return fs.readFileSync('/proc/sys/kernel/apparmor_restrict_unprivileged_userns', 'utf8').trim() === '1'
  } catch {
    return false
  }
}

function hostAppArmorEnabled() {
  try {
    return fs.readFileSync('/sys/module/apparmor/parameters/enabled', 'utf8').trim() === 'Y'
  } catch {
    return false
  }
}

/**
 * docker-default denies writes under /proc/self (uid_map, setgroups, gid_map)
 * and denies mount. Guest identity needs both, so the denial is EACCES (13),
 * not the seccomp EPERM (1). The Ubuntu userns sysctl is only one of the cases.
 */
export function cragV2NeedsApparmorUnconfined(options = {}) {
  if (Object.hasOwn(options, 'appArmorEnabled') || Object.hasOwn(options, 'userNamespaceRestricted')) {
    return options.appArmorEnabled === true || options.userNamespaceRestricted === true
  }
  return hostAppArmorEnabled() || apparmorUserNamespaceRestricted()
}

/** Ubuntu restricts even unconfined tasks after entering a user namespace. */
export function cragDockerAppArmorProfile(options = {}) {
  const restricted = Object.hasOwn(options, 'userNamespaceRestricted')
    ? options.userNamespaceRestricted === true
    : apparmorUserNamespaceRestricted()
  if (restricted) return 'vm2api-crag-docker'
  return cragV2NeedsApparmorUnconfined(options) ? 'unconfined' : null
}

// Root in the runner must write into the slot-uid 0700 dirs and drop qemu to the slot uid.
export const KVM_CAPS = ['SETUID', 'SETGID', 'SETPCAP', 'CHOWN', 'FOWNER', 'DAC_OVERRIDE']

function kvmContainerMemory(mem) {
  return `${memoryMiB(mem) + KVM_MEMORY_OVERHEAD_MIB}m`
}

export { OS_REGISTRY, OS_CATALOG, OS_ORDER, imageForKernel, normalizeOsKernel } from './os-catalog.mjs'
export { dockerLxcfsMountArgs } from './custom-os-runtime.mjs'
export { normalizeTimezone, US_TIMEZONES } from '../core/timezone.mjs'
export const STANDARD_LOCALE = 'en_US.UTF-8'

const GENERAL_OS_ORDER = OS_ORDER.filter((k) => !OS_CATALOG[k]?.cragOnly)

export function kernelForIndex(i) {
  const pool = GENERAL_OS_ORDER.length ? GENERAL_OS_ORDER : OS_ORDER
  return pool[(Number(i) - 1) % pool.length]
}

function dockerGuestImage(kernel, nativeCrag) {
  return nativeCrag ? `${imageForKernel(kernel)}-arm64` : imageForKernel(kernel)
}

function imagePlatform(stdout) {
  try {
    const [image] = JSON.parse(stdout)
    return `${image.Os}/${image.Architecture}`
  } catch {
    return ''
  }
}

function guestPlatform(nativeCrag) {
  return ['--platform', nativeCrag ? 'linux/arm64' : 'linux/amd64']
}

/**
 * Runner tags are mutable: re-pull before creating a container so runner fixes reach
 * hosts that cached an older tag. Unreachable registry falls back to the local image,
 * then to the in-repo Dockerfile.
 */
export async function ensureSlotImage(kernel, { run = shAsync, projectRoot, runtime, nativeCrag = false } = {}) {
  const kvm = runtime === 'kvm' || runtime === RUNTIME_KVM
  const platform = guestPlatform(nativeCrag)
  const image = kvm ? kvmImageForKernel(kernel) : dockerGuestImage(kernel, nativeCrag)
  const matchesPlatform = async () => {
    const cached = await run(['docker', 'image', 'inspect', image], { timeout: 10_000 })
    return cached.ok && imagePlatform(cached.stdout) === platform[1]
  }
  const pulled = await run(['docker', 'pull', ...platform, image], { timeout: 300_000 })
  if (await matchesPlatform()) return { ok: true, action: pulled.ok ? 'pulled' : 'present', image }
  const build = async (args) => {
    const built = await run(['docker', 'build', ...platform, '-t', image, ...args], { timeout: 900_000 })
    if (!built.ok) return { ok: false, error: built.stderr || `docker build ${image} failed` }
    if (!(await matchesPlatform())) return { ok: false, error: `guest image ${image} unavailable for ${platform[1]}` }
    return { ok: true, action: 'built', image }
  }
  if (kvm) {
    const dir = path.join(projectRoot || MODULE_ROOT, KVM_BUILD_DIR)
    if (!fs.existsSync(path.join(dir, 'Dockerfile'))) {
      return { ok: false, error: `guest image ${image} not available and no build context at ${dir}` }
    }
    const cloud = (OS_CATALOG[kernel] || OS_CATALOG['ubuntu-24.04']).kvm?.cloud_image || ''
    return build(['--build-arg', `CLOUD_IMAGE_URL=${cloud}`, dir])
  }
  const dir = path.join(projectRoot || MODULE_ROOT, 'docker', 'kin-os', buildDirForKernel(kernel))
  if (!fs.existsSync(path.join(dir, 'Dockerfile'))) {
    return { ok: false, error: `guest image ${image} not available and no build context at ${dir}` }
  }
  return build([dir])
}

export function parseVmIndex(value) {
  const s = String(value || '')
  const m = s.match(/^vm-(\d+)$/i) || s.match(/^0*(\d+)$/)
  return m ? Number(m[1]) : null
}

export function padVm(n) {
  return String(n).padStart(2, '0')
}

export function nextNumericIndex(vms) {
  const used = new Set()
  for (const v of vms || []) {
    const n = parseVmIndex(v?.name) ?? parseVmIndex(v?.id)
    if (n) used.add(n)
  }
  let n = 1
  while (used.has(n)) n++
  return n
}

function shAsync(argv, opts = {}) {
  return new Promise((resolve) => {
    execFile(
      argv[0],
      argv.slice(1),
      {
        encoding: 'utf8',
        timeout: opts.timeout ?? 90_000,
        maxBuffer: 1024 * 1024,
      },
      (error, stdout, stderr) => {
        resolve({
          ok: !error,
          stdout: String(stdout || '').trim(),
          stderr: String(stderr || error?.message || '').trim(),
          ...(error ? { code: error.code } : {}),
        })
      },
    )
  })
}

function sh(argv, opts = {}) {
  try {
    const out = execFileSync(argv[0], argv.slice(1), {
      encoding: 'utf8',
      timeout: opts.timeout ?? 90_000,
      stdio: ['ignore', 'pipe', 'pipe'],
    })
    return { ok: true, stdout: out.trim(), stderr: '' }
  } catch (e) {
    return {
      ok: false,
      stdout: String(e.stdout || '').trim(),
      stderr: String(e.stderr || e.message || '').trim(),
      code: e.status,
    }
  }
}

export function containerName(vmId) {
  return `kin-${String(vmId || '').replace(/^vm-/, '')}`
}

/** Remove a stopped slot container so the next boot is created under a new id. */
export function discardSlotContainer(vmId, { run = sh } = {}) {
  const name = containerName(vmId)
  const outcome = inspectContainerOutcome(name, { run })
  if (outcome.status === 'missing') return { ok: true, removed: false }
  if (outcome.status !== 'found') {
    return {
      ok: false,
      code: 'container_inspect_failed',
      error: outcome.error || '检查容器状态失败，无法确认槽位已关机',
    }
  }
  if (outcome.container.running || outcome.container.restarting) {
    return { ok: false, code: 'vm_running', error: '容器仍在运行，不能改编号' }
  }
  const removed = run(['docker', 'rm', name])
  if (!removed.ok && !isDockerInspectNotFound(removed)) {
    return { ok: false, code: 'container_remove_failed', error: removed.stderr || '移除旧容器失败' }
  }
  return { ok: true, removed: true }
}

export function officialCcUidGid(vmId) {
  const n = parseVmIndex(vmId) || 1
  return { uid: UID_BASE + n, gid: Number(process.env.KIN_VM_GID || GID) }
}

export function displayName(vmId) {
  return String(vmId || '').replace(/^vm-/, '')
}

function parseInspectStdout(name, stdout) {
  const [
    running,
    pid,
    networkMode,
    startedAt,
    image,
    hostname,
    runtime,
    role,
    restarting,
    restartPolicy,
    securityOpts,
    init,
    imageId,
  ] = stdout.split('|')
  // Docker reports Running=true during a restart-policy backoff; nothing can be exec'd there.
  const crashLooping = restarting === 'true'
  return {
    name,
    running: running === 'true' && !crashLooping,
    restarting: crashLooping,
    pid: Number(pid) || 0,
    ip: networkMode === 'host' ? PUBLIC_IP : null,
    networkMode: networkMode || null,
    startedAt: startedAt || null,
    image: image || null,
    imageId: imageId || null,
    hostname: hostname || null,
    runtime: String(runtime || '').trim() || null,
    role: String(role || '').trim() || null,
    restartPolicy: restartPolicy || null,
    securityOpts: securityOpts ? JSON.parse(securityOpts) : [],
    init: init === 'true',
  }
}

const INSPECT_FORMAT =
  '{{.State.Running}}|{{.State.Pid}}|{{.HostConfig.NetworkMode}}|{{.State.StartedAt}}|{{.Config.Image}}|{{.Config.Hostname}}|{{index .Config.Labels "kin.vm.runtime"}}|{{index .Config.Labels "kin.vm.role"}}|{{.State.Restarting}}|{{.HostConfig.RestartPolicy.Name}}|{{json .HostConfig.SecurityOpt}}|{{.HostConfig.Init}}|{{.Image}}'

export function resolveLocalImageId(image, { run = sh } = {}) {
  const ref = String(image || '').trim()
  if (!ref) return null
  const r = run(['docker', 'image', 'inspect', '--format', '{{.Id}}', ref], { timeout: 5_000 })
  if (!r.ok) return null
  const id = String(r.stdout || '').trim()
  return id || null
}

/** True when a local container's backing image ID differs from the host's current target tag ID. */
export function slotContainerImageMismatch(existing, vm, { run = sh } = {}) {
  if (!existing || !vm || vm.node_id) return false
  const kvm = isKvmRuntime(vm)
  if (kvm && /^sha256:[a-f0-9]{64}$/.test(String(vm.machine?.kvm_image_id || ''))) return false
  const kernel = vm.kernel && OS_CATALOG[vm.kernel] ? vm.kernel : 'ubuntu-24.04'
  const nativeCrag = !kvm && !vm.node_id && resolveKernelDataplane(vm) === 'crag' && cragSlotArch('', vm) === 'arm64'
  const targetImage = kvm ? kvmImageForKernel(kernel) : dockerGuestImage(kernel, nativeCrag)
  const targetImageId = resolveLocalImageId(targetImage, { run })
  return !!(targetImageId && existing.imageId && existing.imageId !== targetImageId)
}

/**
 * @returns {{ status: 'found', container: object } | { status: 'missing' } | { status: 'error', error: string, code?: number }}
 */
export function inspectContainerOutcome(name, { run = sh } = {}) {
  const r = run(['docker', 'inspect', '--format', INSPECT_FORMAT, name])
  if (r.ok) return { status: 'found', container: parseInspectStdout(name, r.stdout) }
  if (isDockerInspectNotFound(r)) return { status: 'missing' }
  return {
    status: 'error',
    error: (r.stderr || r.stdout || 'docker inspect failed').trim(),
    code: r.code,
  }
}

export function inspectContainer(name, opts) {
  const outcome = inspectContainerOutcome(name, opts)
  return outcome.status === 'found' ? outcome.container : null
}

/** CRAG startup must reach admission; SOCKS slots also need their control-plane egress restored. */
export function slotRestartPolicy(vm, routing) {
  return resolveKernelDataplane(vm, routing) === 'crag' || !isLocalEgressProxy(vm?.proxy) ? 'no' : 'unless-stopped'
}

function updateSlotRestartPolicy(existing, policy, run) {
  if (!existing || existing.restartPolicy === policy) return { ok: true, changed: false }
  const result = run(['docker', 'update', '--restart', policy, existing.name])
  return { ...result, changed: result.ok === true }
}

function cragHostMountMatches(projectRoot, result) {
  if (!result.ok) throw new Error('Could not inspect Docker slot mounts')
  const mounts = JSON.parse(result.stdout)
  if (!Array.isArray(mounts)) throw new Error('Invalid Docker slot mount list')
  const mount = mounts.find((item) => item.Destination === CRAG_HOST_MOUNT)
  const source = toHostPath(cragSubscriptionPublicDirectory(projectRoot), { projectRoot })
  return mount?.Type === 'bind' && mount.RW === false && mount.Source === source
}

const mountInspectArgv = (slot) => ['docker', 'inspect', '--format', '{{json .Mounts}}', slot]

function hasCragHostMount(projectRoot, slot) {
  return cragHostMountMatches(projectRoot, sh(mountInspectArgv(slot), { timeout: 3000 }))
}

const subscriptionTargetUnready = () =>
  Object.assign(new Error('A compatible Linux CRAG slot is required.'), {
    status: 409,
    code: 'crag_subscription_target_unready',
  })

/**
 * Checks shared by the sync and async subscription target probes, written as a
 * generator that yields each Docker command (`{ argv, timeout }`) and receives
 * its `{ ok, stdout }` result. The driver decides whether the call blocks.
 */
function* subscriptionTargetChecks(projectRoot, vm, routing, { reclaim = false, allowPrepared = false } = {}) {
  const unsupported = subscriptionTargetUnready
  if (
    process.platform !== 'linux' ||
    typeof vm?.id !== 'string' ||
    !isValidVmId(vm.id) ||
    isNativeNodeVm(vm) ||
    ['darwin', 'macos'].includes(vm.node_platform) ||
    isCodexVm(vm) ||
    (!isKvmRuntime(vm) &&
      String(vm.runtime?.type || vm.runtime_type || 'docker')
        .trim()
        .toLowerCase() !== 'docker')
  )
    throw unsupported()

  let guestMachineId
  if (isKvmRuntime(vm) && !vm.node_id) {
    try {
      guestMachineId = readKvmSubscriptionMachineId(projectRoot, vm, { allowMissingFile: allowPrepared && !reclaim })
    } catch {
      throw unsupported()
    }
  }

  if (allowPrepared && !reclaim) {
    try {
      cragTargetIds(projectRoot, vm)
      return true
    } catch {
      throw unsupported()
    }
  }
  if (vm.node_id || resolveKernelDataplane(vm, routing) !== 'crag' || resolveCragKernelVersion(vm, routing) !== 'v2')
    return false

  const slot = containerName(vm.id)
  const inspected = yield { argv: ['docker', 'inspect', '--format', INSPECT_FORMAT, slot], timeout: 3000 }
  const found = inspectContainerOutcome(slot, { run: () => inspected })
  if (found.status !== 'found' || !found.container?.running) throw unsupported()
  if (isKvmRuntime(vm)) {
    const projected = yield {
      argv: ['docker', ...slotExecArgv(vm, kvmCragSubscriptionStatusCommand(vm, guestMachineId), { user: '0' })],
      timeout: 5000,
    }
    if (!projected.ok) throw unsupported()
  } else {
    const mounts = yield { argv: mountInspectArgv(slot), timeout: 3000 }
    try {
      if (!cragHostMountMatches(projectRoot, mounts)) throw unsupported()
    } catch {
      throw unsupported()
    }
  }
  try {
    if (!installedCragV2Root(projectRoot, vm)) throw unsupported()
    cragTargetIds(projectRoot, vm)
  } catch {
    throw unsupported()
  }
  const capabilities = yield {
    argv: ['docker', ...slotExecArgv(vm, [`${slotHome(vm)}/.kin/crag-v2/crag-v2`, '--license-capabilities'])],
    timeout: 5000,
  }
  try {
    if (capabilities.ok) {
      const flags = JSON.parse(capabilities.stdout)
      if (flags.host_subscription === 1 && (!reclaim || flags.host_subscription_reclaim === 1)) return true
    }
  } catch {}
  throw unsupported()
}

/** Binding needs a compatible package, not a running worker. */
export function assertCragSubscriptionTarget(projectRoot, vm, routing, opts = {}) {
  const checks = subscriptionTargetChecks(projectRoot, vm, routing, opts)
  let step = checks.next()
  while (!step.done) step = checks.next(sh(step.value.argv, { timeout: step.value.timeout }))
  return step.value
}

/**
 * The same checks without blocking the event loop. Panel status counts enabled
 * slots on every refresh; with `execFileSync` that was three Docker calls per
 * slot in series, which on a host with ~30 CRAG slots held the single
 * control-plane process (and every proxied request) for ~40 s.
 */
export async function assertCragSubscriptionTargetAsync(projectRoot, vm, routing, opts = {}, { run = shAsync } = {}) {
  const checks = subscriptionTargetChecks(projectRoot, vm, routing, opts)
  let step = checks.next()
  while (!step.done) step = checks.next(await run(step.value.argv, { timeout: step.value.timeout }))
  return step.value
}

/** An enabled slot has both current host authorization and a ready local runtime. */
export async function isCragSubscriptionSlotEnabled(projectRoot, vm, routing, opts, probe) {
  if (vm.status !== 'running' || vm.node_id || isCodexVm(vm)) return false
  const { ok, license } = checkCragLicense(projectRoot, vm, routing)
  if (!ok || license?.scope !== 'host') return false
  try {
    return await assertCragSubscriptionTargetAsync(projectRoot, vm, routing, opts, probe)
  } catch (error) {
    if (error.code === 'crag_subscription_target_unready') return false
    throw error
  }
}

/** A stopped installation must not be revived by Docker policy before a manual start. */
export function suspendVmRuntimeRestart(vm, { run = sh } = {}) {
  const outcome = inspectContainerOutcome(containerName(vm.id), { run })
  if (outcome.status === 'error') return { ok: false, code: 'kernel_restart_policy_failed', error: outcome.error }
  if (outcome.status === 'missing' || outcome.container.restartPolicy === 'no') return { ok: true }
  const result = run(['docker', 'update', '--restart', 'no', outcome.container.name])
  return { ok: result.ok === true, code: result.ok ? undefined : 'kernel_restart_policy_failed', error: result.stderr }
}

export function isV4CustomOsDockerSlot(vm, routing = {}, options = {}) {
  if (!isCustomOsSlot(vm, options)) return false
  if (!vm || isKvmRuntime(vm) || isCodexVm(vm)) return false
  if (resolveKernelDataplane(vm, routing) !== 'crag' || resolveCragKernelVersion(vm, routing) !== 'v2') return false
  if (options?.headlessBridge === false) return false
  if (isHeadlessBridgeSlot(vm, options)) return true
  const explicitCaps = Array.isArray(options?.capabilities) && options.capabilities.length > 0
  return isCragDebian13Kernel(vm?.kernel) && !explicitCaps
}

/**
 * Security flags for a local Docker slot.
 * - V4 + Custom Debian 13 OS unloads `crag-v2-seccomp.json` and AppArmor overrides
 *   (`vm2api-crag-docker` / `unconfined`), returning to Docker default seccomp & AppArmor
 *   with `--read-only --cap-drop ALL --security-opt no-new-privileges`.
 * - Deliberately keeps Docker slots WITHOUT `PR_SET_DUMPABLE=0` so non-root `kincli`
 *   verification in `crag-core-check.mjs` remains 100% compatible.
 * - Legacy mode / V3 retains the narrow userns seccomp + AppArmor profile unchanged.
 */
export function cragDockerSandboxArgs(vm, routing = {}, options = {}) {
  const crag =
    !isCodexVm(vm) && resolveKernelDataplane(vm, routing) === 'crag' && resolveCragKernelVersion(vm, routing) === 'v2'
  if (!crag) return ['--security-opt', 'no-new-privileges']
  if (isV4CustomOsDockerSlot(vm, routing, options) && !isNativeMultisessionSlot(vm, routing, options)) {
    return ['--security-opt', 'no-new-privileges', '--init']
  }
  const profile = cragDockerAppArmorProfile(options)
  return [
    '--security-opt',
    'no-new-privileges',
    '--init',
    '--security-opt',
    `seccomp=${CRAG_V2_SECCOMP_PATH}`,
    ...(profile ? ['--security-opt', `apparmor=${profile}`] : []),
  ]
}

/**
 * Extra tmpfs & read-only mounts for V4 + Custom Debian 13 OS Docker slots:
 *   - dedicated `/run/kin/bridge` tmpfs (decoupled from `/tmp` 32m)
 *   - host read-only shared store `/opt/kin/store:ro`
 *   - per-slot read-only `/etc/claude-code/managed-settings.d:ro` (when present)
 */
export function cragCustomOsDockerMountArgs(
  vm,
  {
    routing = {},
    projectRoot = '',
    hostOf = (p) => p,
    computerDir = '',
    sharedStoreHostDir = '',
    storeSource = '',
    followCurrentCrag = false,
    managedSettingsDir = '',
    runtimeMode,
    capabilities,
    headlessBridge,
  } = {},
) {
  if (!isV4CustomOsDockerSlot(vm, routing, { runtimeMode, capabilities, headlessBridge })) return []
  const args = ['--tmpfs', `${CUSTOM_OS_BRIDGE_TMPFS_DIR}:${CUSTOM_OS_BRIDGE_TMPFS_OPTS}`]
  const arch = cragSlotArch(projectRoot, vm)
  const storeDir = resolveHostSharedStoreDir(projectRoot, { sharedStoreHostDir, storeArch: arch })
  const autoCreateStore = Boolean(projectRoot && storeDir && !sharedStoreHostDir && isCragDebian13Kernel(vm?.kernel))
  if (storeDir && (sharedStoreHostDir || autoCreateStore || fs.lstatSync(storeDir, { throwIfNoEntry: false }))) {
    if (projectRoot && followCurrentCrag) {
      // Preflight can migrate current, and another slot can publish during the pull.
      // Validate the live pair without republishing either pointer from this reader.
      const current = resolveSharedStoreCragCurrentDir(storeDir)
      if (
        !current ||
        sharedStoreCragWouldChange(current, storeDir, arch, {
          allowUnbundledStore: true,
          sharedClaudeStoreRoot: storeDir,
        })
      ) {
        throw new Error('Invalid current CRAG shared store')
      }
    } else if (projectRoot) {
      const storeSync = syncSharedStoreCrag(projectRoot, {
        sharedStoreHostDir,
        arch,
        srcDir: storeSource,
        allowPreviousClaude: Boolean(storeSource),
        createIfMissing: autoCreateStore,
        requireStore: true,
      })
      if (!storeSync.ok) throw Object.assign(new Error(storeSync.error), { code: storeSync.code })
    }
    if (arch === 'arm64') checkSharedStorePath(path.dirname(storeDir), ['arm64'])
    checkSharedStorePath(storeDir, ['claude', 'versions'])
    checkSharedStorePath(storeDir, ['crag', 'versions'])
    if (projectRoot) syncSharedStoreGuestBins(projectRoot, { sharedStoreHostDir: storeDir })
    args.push('--mount', `type=bind,source=${hostOf(storeDir)},target=${CUSTOM_OS_STORE_GUEST_DIR},readonly`)
  }
  return [...args, ...managedSettingsMountArgs(computerDir, managedSettingsDir, hostOf)]
}

function managedSettingsMountArgs(computerDir, managedSettingsDir, hostOf) {
  const slotManagedDir =
    managedSettingsDir ||
    (computerDir ? path.join(computerDir, 'system', 'etc', 'claude-code', 'managed-settings.d') : '')
  if (slotManagedDir && (managedSettingsDir || fs.existsSync(slotManagedDir))) {
    return ['--mount', `type=bind,source=${hostOf(slotManagedDir)},target=${CUSTOM_OS_MANAGED_SETTINGS_D},readonly`]
  }
  return []
}

/** Docker cannot change seccomp or AppArmor on restart. */
export function nativeSlotSandboxNeedsRecreate(existing, vm, routing = {}, options = {}) {
  if (
    !existing ||
    isKvmRuntime(vm) ||
    resolveKernelDataplane(vm, routing) !== 'crag' ||
    resolveCragKernelVersion(vm, routing) !== 'v2'
  )
    return false
  const opts = existing.securityOpts || []
  if (isV4CustomOsDockerSlot(vm, routing, options) && !isNativeMultisessionSlot(vm, routing, options)) {
    const hasLegacyOverride = opts.some(
      (option) => String(option).startsWith('seccomp=') || String(option).startsWith('apparmor='),
    )
    return hasLegacyOverride || existing.init !== true
  }
  const seccompOk = opts.some((option) => {
    if (option === `seccomp=${CRAG_V2_SECCOMP_PATH}`) return true
    if (!option.startsWith('seccomp=')) return false
    try {
      return isDeepStrictEqual(JSON.parse(option.slice('seccomp='.length)), CRAG_V2_SECCOMP)
    } catch {
      return false
    }
  })
  if (!seccompOk) return true
  const profile = cragDockerAppArmorProfile(options)
  return (profile !== null && !opts.includes(`apparmor=${profile}`)) || existing.init !== true
}

/**
 * Security flags for a local KVM runner container when vhost-vsock is active.
 * `socat` inside `kin-kvm` opens `socket(AF_VSOCK, SOCK_STREAM, 0)` to bridge
 * `/slot/run/kernel.sock` and `/slot/kvm/agent.sock` into the guest:
 * - Docker default seccomp denies `AF_VSOCK` (40) with `EPERM`, so we apply a
 *   narrow profile (`kvm-vsock-seccomp.json` = Docker default + `AF_VSOCK` only).
 * - Host `docker-default` AppArmor denies `AF_VSOCK` with `EACCES`, so we pass
 *   `apparmor=unconfined` only when host AppArmor is enabled.
 */
export function kvmVsockSecurityArgs({ vsockActive = false, appArmorEnabled } = {}) {
  if (!vsockActive) return []
  const aaEnabled = typeof appArmorEnabled === 'boolean' ? appArmorEnabled : hostAppArmorEnabled()
  return [
    '--security-opt',
    `seccomp=${KVM_VSOCK_SECCOMP_PATH}`,
    ...(aaEnabled ? ['--security-opt', 'apparmor=unconfined'] : []),
  ]
}

/** Docker cannot change seccomp or AppArmor on restart for KVM vsock runners. */
export function kvmVsockSandboxNeedsRecreate(existing, vm, options = {}) {
  if (!existing || !isKvmRuntime(vm) || !isCustomKvmMode({ vm, ...options })) return false
  const accel = options.accel || vm.runtime?.accel || 'kvm'
  if (accel !== 'kvm') return false
  const vhostReady =
    typeof options.vhostVsockAvailable === 'boolean' ? options.vhostVsockAvailable : isVhostVsockUsable()
  if (!vhostReady) return false
  const opts = existing.securityOpts || []
  const seccompOk = opts.some((option) => {
    if (option === `seccomp=${KVM_VSOCK_SECCOMP_PATH}`) return true
    if (!String(option).startsWith('seccomp=')) return false
    try {
      return isDeepStrictEqual(JSON.parse(String(option).slice('seccomp='.length)), KVM_VSOCK_SECCOMP)
    } catch {
      return false
    }
  })
  if (!seccompOk) return true
  const aaEnabled = typeof options.appArmorEnabled === 'boolean' ? options.appArmorEnabled : hostAppArmorEnabled()
  return aaEnabled && !opts.includes('apparmor=unconfined')
}

/** Migrate existing local slots in place, including paused ones; never start or recreate them. */
export function syncLocalSlotRestartPolicies(vms, { routing, run = sh } = {}) {
  const changed = []
  for (const vm of vms) {
    if (!vm?.id || vm.node_id || isHostRuntime(vm) || slotRestartPolicy(vm, routing) !== 'no') continue
    const inspected = inspectContainerOutcome(containerName(vm.id), { run })
    if (inspected.status === 'missing') continue
    if (inspected.status === 'error') throw new Error(`slot restart policy ${vm.id}: ${inspected.error}`)
    const result = updateSlotRestartPolicy(inspected.container, 'no', run)
    if (!result.ok) throw new Error(`slot restart policy ${vm.id}: ${result.stderr || 'docker update failed'}`)
    if (result.changed) changed.push(vm.id)
  }
  return changed
}

/** Label on GPT slot containers: their PID 1 idles; the Codex kernel runs on the host. */
export const CODEX_SLOT_ROLE = 'codex'

/**
 * PID 1 of a docker slot. Claude slots run kin-kernel. A GPT slot's Codex
 * kernel runs on the host (codex-kernel-supervisor), so its container only
 * holds identity, network and the ops shell: running kin-kernel there boots a
 * Claude local_cli with no Claude credential, which times out and exits every
 * few minutes under `--restart unless-stopped`.
 */
export function slotContainerCommand(vm, { wrapKernel = false, routing = {} } = {}) {
  if (isCodexVm(vm)) return ['sleep', 'infinity']
  const argv = [
    wrapKernel ? `${slotHome(vm)}/.kin/kin-kernel` : '/usr/local/bin/kin-kernel',
    '--gateway-worker',
    '--config',
    '/run/kin/kernel.json',
  ]
  return usesKernelCpuLimit(vm, routing) ? kernelCpuCommand(argv) : argv
}

/**
 * A GPT docker container created before CODEX_SLOT_ROLE still runs kin-kernel as PID 1.
 * A KVM runner never carries the role label (its PID 1 boots the guest), so requiring
 * it would docker rm the VM on every start/reload; same rule as remote codexRoleMatches.
 */
function codexContainerStale(existing, vm) {
  if (!existing || !isCodexVm(vm)) return false
  if (isKvmRuntime(vm) || existing.runtime === 'kvm') return false
  return existing.role !== CODEX_SLOT_ROLE
}

export function containerHasKernelMount(name) {
  const r = sh(['docker', 'inspect', '--format', '{{range .Mounts}}{{println .Destination}}{{end}}', name])
  if (!r.ok) return false
  const dests = r.stdout.split(/\s+/)
  return dests.includes('/usr/local/bin/kin-kernel') || dests.includes('/usr/local/bin')
}

function vmWantsOuterSocks(vm) {
  if (isLocalEgressProxy(vm?.proxy)) return false
  return !!(vm?.proxy_cli_enabled && vm?.proxy && (vm.proxy.host || vm.proxy.url))
}

export function socksUidFor(vm) {
  const n = parseVmIndex(vm?.id) || parseVmIndex(vm?.name) || 1
  return String(UID_BASE + n)
}

export function ensureOuterSocks(vm) {
  if (isLocalEgressProxy(vm?.proxy)) {
    return { ok: true, uid: socksUidFor(vm), transport: 'direct', direct: true }
  }
  if (vm?.proxy_required === false && !vmWantsOuterSocks(vm)) {
    return { ok: true, uid: socksUidFor(vm), transport: 'go-explicit-socks5', proxy_optional: true }
  }
  if (!vmWantsOuterSocks(vm)) return { ok: false, error: 'slot SOCKS5 proxy is required' }
  return { ok: true, uid: socksUidFor(vm), transport: 'go-explicit-socks5' }
}

function runtimeUser(vm) {
  return `${socksUidFor(vm)}:${GID}`
}

function runtimeUidNum(vm) {
  return Number(runtimeUser(vm).split(':')[0])
}

/**
 * The runner is root, so files it creates in run/ and home/ are root-owned; the guest's
 * kincli needs them as the slot uid. Same ownership contract as docker slots (root panel).
 */
export function kvmBindChownArgv(name, vm) {
  return ['docker', 'exec', name, 'chown', '-R', `${runtimeUidNum(vm)}:${GID}`, '/slot/run', '/slot/home']
}

function chownKvmBindMounts(name, vm) {
  const r = sh(kvmBindChownArgv(name, vm), { timeout: 15_000 })
  if (!r.ok) throw new Error(`kvm bind chown: ${(r.stderr || r.stdout || '').trim() || 'failed'}`)
}

function applyKvmBindChown(name, vm) {
  if (!isKvmRuntime(vm)) return null
  try {
    chownKvmBindMounts(name, vm)
    return null
  } catch (error) {
    return { ok: false, error: String(error.message || error) }
  }
}

export function runtimePatch(vm, info, extra = {}) {
  const kernel = vm.kernel || 'ubuntu-24.04'
  const meta = OS_CATALOG[kernel] || OS_CATALOG['ubuntu-24.04']
  const { routing, memory, ...rest } = extra
  vm.runtime = {
    type: runtimeKind(vm) === 'kvm' ? 'kvm' : RUNTIME,
    container: info?.name || containerName(vm.id),
    pid: info?.pid || null,
    stopped: info?.running !== true,
    ip: info?.ip || PUBLIC_IP,
    network: NET,
    network_mode: info?.networkMode || NET,
    started_at: info?.startedAt || rest.started_at || null,
    image: info?.image || (runtimeKind(vm) === 'kvm' ? meta.kvm?.image : meta.image),
    hostname: info?.hostname || displayName(vm.id),
    os: meta.pretty,
    memory: memory || slotMemory(vm, routing),
    user: runtimeUser(vm),
    worker: rest.worker || vm.runtime?.worker || 'rust',
    worker_socket: rest.worker_socket || vm.runtime?.worker_socket || null,
    worker_run_dir: rest.worker_run_dir || vm.runtime?.worker_run_dir || null,
    worker_token_file: rest.worker_token_file || vm.runtime?.worker_token_file || null,
    kernel_socket: rest.kernel_socket || vm.runtime?.kernel_socket || null,
    egress: rest.egress || (isLocalEgressProxy(vm.proxy) ? 'local' : 'explicit-socks5'),
    // Carried across refreshes like the worker paths above: this object is
    // rebuilt from scratch each time, and these two decide which network the
    // slot is attached to and at which address. Losing them would leave a VM
    // sitting on the shared bridge while the control plane looked for a per-VM
    // one that was never created for it.
    egress_mode: rest.egress_mode || vm.runtime?.egress_mode || null,
    shared_ip: rest.shared_ip || vm.runtime?.shared_ip || null,
    ...rest,
    ...(rest.kernel_socket ? { kernel_socket: rest.kernel_socket } : {}),
  }
  return vm
}

function workerPaths(projectRoot, vmId, vm = { id: vmId }) {
  const slotRoot = path.join(projectRoot, 'vms', vmId)
  const runDir = transportWorkerPaths({
    vm,
    homeDir: path.join(slotRoot, 'cli-home'),
    runRoot: String(process.env.KIN_SLOT_RUN_ROOT || '').trim(),
  }).runDir
  return {
    slotRoot,
    runDir,
    socket: path.join(runDir, 'worker.sock'),
    kernelSocket: path.join(runDir, 'kernel.sock'),
    token: path.join(runDir, 'internal.token'),
    config: path.join(runDir, 'worker.json'),
  }
}

function workerRuntimeExtra(worker) {
  return {
    worker_socket: worker.socket,
    worker_run_dir: worker.runDir,
    worker_token_file: worker.token,
    kernel_socket: worker.kernelSocket,
  }
}

function workerProxyUrl(vm) {
  if (!vmWantsOuterSocks(vm)) return null
  return boundProxyUrl(vm.proxy) || null
}

/** host:port only — never include userinfo. */
export function proxyEndpointFromUrl(raw) {
  return socksProxyEndpoint({ url: raw })
}

export function proxyEndpointFromVm(vm) {
  return socksProxyEndpoint(vm?.proxy)
}

export function readWorkerProxyEndpoint(projectRoot, vmId) {
  try {
    const file = workerPaths(projectRoot, vmId).config
    const doc = readJsonParsedCached(file)
    if (!doc || typeof doc !== 'object') return undefined
    return proxyEndpointFromUrl(doc.proxy_url) || null
  } catch {
    return undefined
  }
}

export function readWorkerEgressMode(projectRoot, vmId) {
  try {
    const file = workerPaths(projectRoot, vmId).config
    const doc = readJsonParsedCached(file)
    if (!doc || typeof doc !== 'object') return ''
    return String(doc.egress_mode || '').trim()
  } catch {
    return ''
  }
}

/** Worker still dials a different SOCKS5 than vm.json — hop would refresh through the old exit. */
export function isSlotProxyDesynced(vm, projectRoot) {
  if (readWorkerEgressMode(projectRoot, vm?.id) === 'transparent') return false
  const want = proxyEndpointFromVm(vm)
  if (!want) return false
  const have = readWorkerProxyEndpoint(projectRoot, vm?.id)
  if (have === undefined) return false
  if (!have) return true
  return want !== have
}

/** Publish native kernel telemetry routing. kin-seed remains the sole policy authority. */
export function syncNativeTelemetry(vm, projectRoot, routing = null, { publish = true } = {}) {
  if (!vm?.id || !projectRoot) return { wrote: false, supported: false, enabled: false }
  const supported = !isCodexVm(vm) && !slotHost(vm).native
  const enabled = supported && isTelemetryEnabled(defaultSeedPolicy(vm.seed_policy || {}))
  if (!supported) return { wrote: false, supported, enabled, error: 'telemetry_unsupported' }
  const written = writeKernelConfig(projectRoot, vm, { routing, publish })
  return { wrote: !!written, supported, enabled, changed: written?.changed === true }
}

/** Running container is still attached to a different kin-eg-* than vm.proxy.id. */
export function slotContainerNetworkMismatch(existing, vm) {
  const want = slotNetworkForVm(vm)
  if (!want) return false
  return (existing?.networkMode || '') !== want
}

/** Reload must recreate (not restart) when the kernel is dead, the container crash-loops, egress network moved, or a GPT slot still runs kin-kernel. */
export function slotWorkerNeedsRecreate(existing, vm, paths) {
  if (!existing) return false
  if (existing.restarting) return true
  if (codexContainerStale(existing, vm)) return true
  if (!slotKernelAlive(existing, paths, vm)) return true
  return slotContainerNetworkMismatch(existing, vm)
}

/**
 * Rewrite worker.json from the current vm proxy and bounce the process.
 * Recreate when the kernel is dead, NetworkMode != slotNetworkForVm(vm),
 * or a CRAG v2 container lacks the user-namespace seccomp, AppArmor profile, or init.
 * Otherwise never docker rm — killing a live worker mid-refresh can invalidate the grant.
 * KVM without a relay sock is still live and must not be recreated for that reason.
 * KVM restarts the guest kin-kernel unit; docker restart would reboot the VM.
 */
export async function reloadSlotWorker(vm, projectRoot, { routing } = {}) {
  if (usesHostCodexRuntime(vm)) {
    const runtime = isHostRuntime(vm)
      ? { ...(vm.runtime || {}), type: RUNTIME_HOST, stopped: false }
      : vm.runtime || { type: RUNTIME_HOST, stopped: false }
    return { ok: true, action: 'reloaded', host: true, runtime }
  }
  const resolvedRouting = resolveSlotRouting(projectRoot, routing)
  return withCragRuntimeAdmission(vm, projectRoot, { routing: resolvedRouting, action: 'reload' }, () =>
    reloadSlotWorkerAdmitted(vm, projectRoot, { routing: resolvedRouting }),
  )
}

async function reloadSlotWorkerAdmitted(vm, projectRoot, { routing }) {
  const licensed = checkCragLicense(projectRoot, vm, routing)
  if (!licensed.ok) return licensed
  if (!vm?.id) return { ok: false, error: 'vm required' }
  // Outside the cached-config fallback: invalid quotas must never reach restart.
  if (!isKvmRuntime(vm)) slotDockerCpus(vm)
  if (vm.kernel_installation?.kernel === 'crag' && resolveKernelDataplane(vm, routing) === 'crag') {
    const installed = inspectInstalledCragEntry(projectRoot, vm)
    if (!installed.ok) return installed
  }
  const paths = workerPaths(projectRoot, vm.id, vm)
  const name = containerName(vm.id)
  let worker
  try {
    if (!isLocalEgressProxy(vm.proxy) && vm.proxy_required !== false && !workerProxyUrl(vm))
      throw new Error('slot SOCKS5 proxy is required')
    worker = writeWorkerFiles(vm, projectRoot, { routing })
  } catch (error) {
    if (!fs.existsSync(paths.config) || !fs.existsSync(paths.token)) {
      return { ok: false, error: String(error.message || error) }
    }
    worker = paths
  }
  const existing = inspectContainer(name)
  if (!existing) return startVmRuntimeAdmitted(vm, projectRoot, { recreate: false, routing })
  // Before the KVM branch so a runner on the wrong kin-eg-* is recreated too.
  // Docker restart keeps HostConfig, so a pre-sandbox CRAG v2 container stays EPERM until rm.
  if (
    slotWorkerNeedsRecreate(existing, vm, paths) ||
    nativeSlotSandboxNeedsRecreate(existing, vm, routing) ||
    kvmVsockSandboxNeedsRecreate(existing, vm)
  ) {
    return startVmRuntimeAdmitted(vm, projectRoot, { recreate: true, routing })
  }
  // A stopped local Docker slot with a host permit may still need the read-only entitlement bind.
  if (licensed.license?.scope === 'host' && !existing.running && !isKvmRuntime(vm)) {
    return startVmRuntimeAdmitted(vm, projectRoot, { recreate: false, routing })
  }
  const restartPolicy = updateSlotRestartPolicy(existing, slotRestartPolicy(vm, routing), sh)
  if (!restartPolicy.ok) return { ok: false, error: restartPolicy.stderr || 'slot restart policy update failed' }
  if (isKvmRuntime(vm)) {
    if (!existing.running) {
      const r = sh(['docker', 'start', name], { timeout: 60_000 })
      if (!r.ok) return { ok: false, error: r.stderr || 'docker start failed' }
      const chownErr = applyKvmBindChown(name, vm)
      if (chownErr) return chownErr
      runtimePatch(vm, inspectContainer(name), {
        ...workerRuntimeExtra(worker),
        memory: slotMemory(vm, routing),
        routing,
      })
      return { ok: true, action: 'started', runtime: vm.runtime }
    }
    const chownErr = applyKvmBindChown(name, vm)
    if (chownErr) return chownErr
    if (resolveKernelDataplane(vm, routing) === 'crag') {
      try {
        if (!(await publishKvmCragLicense(projectRoot, vm, { force: true }))) {
          return { ok: false, code: 'crag_guest_license_sync_failed', error: 'CRAG guest is not ready' }
        }
      } catch (error) {
        return { ok: false, code: error.code || 'crag_guest_license_sync_failed', error: error.message }
      }
    } else if (!vm.node_id) {
      try {
        await clearKvmCragSubscription(projectRoot, vm)
      } catch (error) {
        return { ok: false, code: error.code || 'crag_subscription_projection_failed', error: error.message }
      }
    }
    const r = sh(
      [
        'docker',
        ...slotExecArgv(
          { ...vm, runtime: { ...vm.runtime, container: name } },
          kvmCragAppArmorCommand({ restart: true }),
          { user: '0', interactive: true },
        ),
      ],
      { timeout: 60_000 },
    )
    if (!r.ok) return { ok: false, error: r.stderr || 'guest kernel restart failed' }
    runtimePatch(vm, inspectContainer(name), {
      ...workerRuntimeExtra(worker),
      memory: slotMemory(vm, routing),
      routing,
    })
    return { ok: true, action: 'reloaded', runtime: vm.runtime }
  }
  const cmd = existing.running ? ['docker', 'restart', name] : ['docker', 'start', name]
  const r = sh(cmd, { timeout: 60_000 })
  if (!r.ok) return { ok: false, error: r.stderr || `${cmd.join(' ')} failed` }
  runtimePatch(vm, inspectContainer(name), { ...workerRuntimeExtra(worker), memory: slotMemory(vm, routing), routing })
  return { ok: true, action: existing.running ? 'reloaded' : 'started', runtime: vm.runtime }
}

/**
 * A running docker slot is live when its PID1 kernel has bound run/kernel.sock.
 * KVM's relay socket appears only after guest boot (minutes under TCG); a
 * running runner is enough — missing sock must not docker rm the VM.
 */
export function slotKernelAlive(existing, paths, vm) {
  if (isKvmRuntime(vm) || existing?.runtime === 'kvm') return true
  if (isCodexVm(vm) && existing?.role === CODEX_SLOT_ROLE) return true
  return fs.existsSync(paths.kernelSocket)
}

function readProjectRouting(projectRoot) {
  try {
    return readRoutingConfigFile(projectRoot)
  } catch {
    return null
  }
}

export function resolveSlotRouting(projectRoot, routing) {
  if (routing != null) return routing
  return readProjectRouting(projectRoot) || {}
}

export function writeWorkerFiles(vm, projectRoot, { transparent, routing, accel } = {}) {
  assertProxyAllowed(vm.proxy)
  const paths = workerPaths(projectRoot, vm.id, vm)
  const uid = runtimeUidNum(vm)
  const gid = Number(GID)
  const root = typeof process.getuid === 'function' && process.getuid() === 0
  const dirMode = root ? 0o700 : 0o2770
  const fileMode = root ? 0o600 : 0o640
  fs.mkdirSync(paths.runDir, { recursive: true, mode: dirMode })
  fs.chmodSync(paths.runDir, dirMode)
  try {
    fs.chownSync(paths.runDir, root ? uid : -1, root ? gid : process.getgid())
  } catch {}
  const shareRuntimeFile = (file) => {
    try {
      fs.chmodSync(file, fileMode)
    } catch {}
  }
  let token = ''
  try {
    token = fs.readFileSync(paths.token, 'utf8').trim()
  } catch {}
  if (!token) token = crypto.randomBytes(32).toString('hex')
  replaceSlotOwnedFile(paths.token, token + '\n', vm)
  shareRuntimeFile(paths.token)
  const wantNet = String(slotNetworkForVm(vm) || '')
  const liveNet = String(inspectContainer(containerName(vm.id))?.networkMode || '')
  const onEgress =
    transparent === true || (transparent !== false && (wantNet.startsWith('kin-eg-') || liveNet.startsWith('kin-eg-')))
  const local = isLocalEgressProxy(vm.proxy)
  const proxyUrl = onEgress || local ? '' : workerProxyUrl(vm) || ''
  if (!onEgress && !local && vm.proxy_required !== false && !proxyUrl) throw new Error('slot SOCKS5 proxy is required')
  const testEndpoints = process.env.KIN_WORKER_TEST_ENDPOINTS === '1'
  const resolvedRouting = resolveSlotRouting(projectRoot, routing)
  const nodePaths = slotHost(vm).slotPaths?.(vm) || null
  const workerConfig = {
    vm_id: vm.id,
    socket_path: nodePaths ? `${nodePaths.run}/worker.sock` : '/run/kin/worker.sock',
    credential_path: nodePaths ? `${nodePaths.claude}/credentials.json` : `${slotClaudeDir(vm)}/credentials.json`,
    proxy_url: proxyUrl,
    proxy_required: onEgress || local ? false : vm.proxy_required !== false,
    internal_token: token,
    delivery_mode: 'realtime',
    refresh_skew_seconds: 300,
    request_timeout_seconds: 0,
    first_byte_timeout_seconds: 600,
    idle_timeout_seconds: Math.ceil(streamIdleTimeoutMs(resolvedRouting) / 1000),
    max_request_bytes: maxRequestBytes(resolvedRouting),
    max_response_bytes: 64 * 1024 * 1024,
    max_event_bytes: 64 * 1024 * 1024,
    test_endpoints: testEndpoints,
    runtime_kind: runtimeKind(vm),
    cli_version: profileForPreset(resolveSlotPersonaPreset(vm, resolvedRouting)).cliVersion,
  }
  if (onEgress || local) workerConfig.egress_mode = 'transparent'
  if (testEndpoints) {
    const anthropicBaseUrl = String(process.env.KIN_ANTHROPIC_BASE_URL || '').trim()
    const oauthTokenUrl = String(process.env.KIN_OAUTH_TOKEN_URL || '').trim()
    if (anthropicBaseUrl) workerConfig.anthropic_base_url = anthropicBaseUrl
    if (oauthTokenUrl) workerConfig.oauth_token_url = oauthTokenUrl
  }
  const workerBody = JSON.stringify(workerConfig, null, 2) + '\n'
  let workerSame = false
  try {
    workerSame = fs.readFileSync(paths.config, 'utf8') === workerBody
  } catch {}
  if (workerSame) chownSlotRuntimeFile(paths.config, vm)
  else replaceSlotOwnedFile(paths.config, workerBody, vm)
  shareRuntimeFile(paths.config)
  const allowed = assertCliHopAllowed(vm, resolvedRouting)
  if (!allowed.ok) throw new Error(allowed.error)
  const kernel = writeKernelConfig(projectRoot, vm, {
    token,
    proxyUrl,
    proxyRequired: vm.proxy_required !== false,
    officialCcInference: resolveOfficialCcInference(vm, resolvedRouting),
    timezone: vm.timezone || '',
    routing: resolvedRouting,
    accel: accel || vm?.runtime?.accel || '',
  })
  // Slot uid is added via --group-add. These files stay in the control-plane
  // group; chownSlotRuntimeFile would move a successful chown back to KIN_VM_GID.
  try {
    fs.chmodSync(paths.token, 0o600)
  } catch {}
  shareRuntimeFile(paths.config)
  if (kernel?.configPath) shareRuntimeFile(kernel.configPath)
  ensureSlotClaudeOwnership(path.join(projectRoot, 'vms', vm.id, 'cli-home'), uid, gid)
  if (!vm?.node_id && isKvmRuntime(vm) && isCustomKvmMode({ vm })) {
    const kvmDir = path.join(projectRoot, 'vms', vm.id, 'kvm')
    const sockPath = path.join(kvmDir, 'agent.sock')
    if (fs.existsSync(sockPath) && readSlotAgentToken(kvmDir)) {
      void syncCustomKvmSlotFiles(projectRoot, vm, {
        runDir: paths.runDir,
        targets: ['worker_config'],
        timeoutMs: 2500,
      }).catch(() => {})
    }
  }
  return { ...paths, kernelSocket: kernel?.socketPath || paths.kernelSocket }
}

/** Running slots survive Node deploy. Only an explicit recreate or a crash-looping container may docker rm -f. */
export function shouldReplaceSlotContainer({
  existing,
  recreate = false,
  network,
  image,
  imageId = null,
  runtime,
} = {}) {
  if (!existing) return false
  if (recreate === true) return true
  if (existing.restarting) return true
  if (existing.running) return false
  const wrongNet = network != null && existing.networkMode && existing.networkMode !== network
  const wrongImg =
    (image != null && existing.image && existing.image !== image) ||
    (imageId != null && existing.imageId && existing.imageId !== imageId)
  const haveRuntime = existing.runtime || 'docker'
  const wrongRuntime = runtime != null && haveRuntime !== runtime
  return !!(wrongNet || wrongImg || wrongRuntime)
}

function kvmEnvPairs(vm, { uid, gid, memMb, accel, hostName, machineId, shares, smbios, routing }) {
  const m = kvmMachineFields(vm, routing)
  // Current kin-kvm-entry requires these vars, then uses qemu-smbios.args for -smbios.
  // A missing fingerprint field stays "-", never the OptiPlex default. smc_version and
  // rom_hex have no device property, so they are not environment variables.
  const s = smbios || m.smbios
  const slotName = displayName(vm.id)
  return [
    `KIN_VM_ID=${vm.id}`,
    `KIN_VM_NAME=${slotName}`,
    `KIN_VM_OS=${vm.kernel}`,
    `TZ=${vm.timezone || vm.fingerprint?.timezone || vm.machine_profile?.timezone || 'UTC'}`,
    `LANG=${vm.locale || vm.fingerprint?.locale || vm.machine_profile?.locale || STANDARD_LOCALE}`,
    `KIN_KVM_UID=${uid}`,
    `KIN_KVM_GID=${gid}`,
    `KIN_KVM_MEMORY_MB=${memMb}`,
    `KIN_KVM_VCPUS=${m.vcpus}`,
    `KIN_KVM_DISK_GB=${m.disk_gb}`,
    `KIN_KVM_CPU_MODEL=${m.cpu_model}`,
    `KIN_KVM_MAC=${m.mac}`,
    `KIN_KVM_SMBIOS_MANUFACTURER=${s.manufacturer}`,
    `KIN_KVM_SMBIOS_PRODUCT=${s.product}`,
    `KIN_KVM_SMBIOS_VERSION=${s.version}`,
    `KIN_KVM_SMBIOS_FAMILY=${s.family}`,
    `KIN_KVM_SMBIOS_SERIAL=${s.serial}`,
    `KIN_KVM_SMBIOS_UUID=${coerceRfc4122Uuid(s.uuid)}`,
    `KIN_KVM_DISK_SERIAL=${m.disk_serial}`,
    `KIN_KVM_HOSTNAME=${hostName}`,
    `KIN_KVM_MACHINE_ID=${machineId}`,
    `KIN_KVM_ACCEL=${accel}`,
    `KIN_KVM_SHARES=${shares}`,
    ...(usesKernelCpuLimit(vm, routing) ? ['KIN_KVM_KERNEL_CPU_LIMIT=1'] : []),
  ]
}

/** An existing container keeps the hostname and mounts it was created with. */
export function shouldPublishComputer(existing) {
  return !existing
}

function splitSmbios(body) {
  const parts = []
  let cur = ''
  for (let i = 0; i < body.length; i++) {
    if (body[i] === ',' && body[i + 1] === ',') {
      cur += ','
      i++
      continue
    }
    if (body[i] === ',') {
      parts.push(cur)
      cur = ''
      continue
    }
    cur += body[i]
  }
  parts.push(cur)
  return parts
}

function readFingerprintSmbios(kvmDir) {
  let text
  try {
    text = fs.readFileSync(path.join(kvmDir, 'fingerprint', 'qemu-smbios.args'), 'utf8')
  } catch {
    return null
  }
  const lines = text
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter(Boolean)
  let uuid = ''
  let type1 = ''
  for (let i = 0; i < lines.length; i++) {
    if (lines[i] === '-uuid' && lines[i + 1] && !lines[i + 1].startsWith('-')) uuid = lines[++i]
    else if (lines[i] === '-smbios' && lines[i + 1]?.startsWith('type=1,')) type1 = lines[++i]
  }
  if (!type1 && !uuid) return null
  const fields = {}
  for (const part of splitSmbios(type1)) {
    const eq = part.indexOf('=')
    if (eq > 0) fields[part.slice(0, eq)] = part.slice(eq + 1)
  }
  const pick = (key) => {
    const value = String(fields[key] || '').trim()
    return value || '-'
  }
  return {
    manufacturer: pick('manufacturer'),
    product: pick('product'),
    version: pick('version'),
    family: pick('family'),
    serial: pick('serial'),
    uuid: coerceRfc4122Uuid(String(fields.uuid || uuid || '').trim()),
  }
}

/**
 * Host directory bind-mounted into slots: only kin-worker, kin-kernel and kin-oauth-auth,
 * never the full deploy bin/ (which also holds kin-egress, kin-api-kernel, etc.). It sits under data/: the control
 * container bind-mounts only bin/, data/, share/, vms/ and src/config, so a dir elsewhere would
 * exist only inside it and the host would mount an empty one into the slot. Entries are hard
 * links (copies across mounts): a symlink to the host path dangles inside the slot.
 */
function fileDigest(file) {
  return crypto.createHash('sha256').update(fs.readFileSync(file)).digest('hex')
}

export function slotGuestBinDir(projectRoot) {
  return path.join(projectRoot, 'data', 'run', 'slot-guest-bin')
}

export function oauthAuthBinPath(projectRoot) {
  return String(process.env.KIN_OAUTH_AUTH_BIN || '').trim() || path.join(projectRoot, 'bin', 'kin-oauth-auth')
}

/**
 * Sync host `bin/{kin-oauth-auth,kin-worker}` into `<sharedStoreDir>/bin/` as read-only (`0555`)
 * so custom-os Docker and custom-erofs KVM guests resolve `/usr/local/bin/kin-{oauth-auth,worker}`
 * through `/opt/kin/store:ro` without 9p or baking closed-source ELFs into the OS image.
 * Missing host binaries are skipped silently for unit-test/partial-install environments.
 */
export function syncSharedStoreGuestBins(
  projectRoot,
  {
    sharedStoreHostDir = '',
    oauthAuthBin = projectRoot ? oauthAuthBinPath(projectRoot) : '',
    workerBin = '',
    includeSystemBins = true,
  } = {},
) {
  const storeHost = resolveHostSharedStoreDir(projectRoot, { sharedStoreHostDir })
  if (!storeHost || !fs.existsSync(storeHost)) {
    return { ok: true, dir: '', synced: [], present: [] }
  }
  const resolvedWorker =
    String(workerBin || '').trim() ||
    resolvePackagedBin('kin-worker', {
      envVars: ['KIN_WORKER_BIN'],
      projectRoot,
      includeRepoRoot: false,
      includeSystemBins,
      verifyEnvExists: true,
      fallback: includeSystemBins && fs.existsSync(WORKER_BIN) ? WORKER_BIN : '',
    })
  const candidates = [
    ['kin-oauth-auth', String(oauthAuthBin || '').trim()],
    ['kin-worker', resolvedWorker],
  ]
  const binDir = path.join(storeHost, 'bin')
  for (const [name] of candidates) checkSharedStorePath(storeHost, ['bin'], name)
  const synced = []
  const present = []
  for (const [name, srcPath] of candidates) {
    if (!srcPath) continue
    const srcStat = fs.statSync(srcPath, { throwIfNoEntry: false })
    if (!srcStat?.isFile()) continue
    const target = fs.realpathSync(srcPath)
    fs.mkdirSync(binDir, { recursive: true, mode: 0o755 })
    const dest = path.join(binDir, name)
    let upToDate = false
    try {
      const cur = fs.lstatSync(dest)
      const modeOk = process.platform === 'win32' || (cur.mode & 0o777) === 0o555
      if (cur.isFile() && cur.size === srcStat.size && modeOk && fileDigest(dest) === fileDigest(target)) {
        upToDate = true
      }
    } catch {}
    if (!upToDate) {
      const tmp = path.join(binDir, `.${name}.tmp.${crypto.randomBytes(4).toString('hex')}`)
      try {
        fs.copyFileSync(target, tmp, fs.constants.COPYFILE_EXCL)
        if (process.platform !== 'win32') fs.chmodSync(tmp, 0o555)
        fs.renameSync(tmp, dest)
        if (process.platform !== 'win32') fs.chmodSync(dest, 0o555)
      } catch (err) {
        try {
          fs.rmSync(tmp, { force: true })
        } catch {}
        throw err
      }
      synced.push(name)
    }
    present.push(name)
  }
  return { ok: true, dir: present.length ? binDir : '', synced, present }
}

export function ensureSlotGuestBinDir(
  projectRoot,
  { workerBin, kernelBin, oauthAuthBin = oauthAuthBinPath(projectRoot) } = {},
) {
  if (!projectRoot) throw new Error('projectRoot required')
  const dir = slotGuestBinDir(projectRoot)
  fs.mkdirSync(dir, { recursive: true, mode: 0o755 })
  const link = (name, binPath) => {
    // The dir is shared by every slot: a slot that does not mount a binary must not remove it.
    if (!binPath) return
    const dest = path.join(dir, name)
    const src = fs.statSync(binPath, { throwIfNoEntry: false })
    if (!src?.isFile()) {
      try {
        fs.unlinkSync(dest)
      } catch {}
      return
    }
    // link(2) does not follow symlinks, and a symlink to a host path dangles inside the slot.
    const target = fs.realpathSync(binPath)
    try {
      const cur = fs.lstatSync(dest)
      if (cur.isFile() && cur.dev === src.dev && cur.ino === src.ino) return
      // bin/ and data/ are separate bind mounts in the control container, so this is usually a copy.
      if (cur.isFile() && cur.size === src.size && fileDigest(dest) === fileDigest(target)) return
    } catch {}
    const tmp = `${dest}.${process.pid}.tmp`
    fs.rmSync(tmp, { force: true })
    try {
      try {
        fs.linkSync(target, tmp)
      } catch {
        // EXDEV across mounts, or EPERM under fs.protected_hardlinks: a copy works for both.
        fs.copyFileSync(target, tmp)
        fs.chmodSync(tmp, src.mode & 0o777)
      }
      // rename swaps the entry inside the mounted dir, so running slots see the new file.
      fs.renameSync(tmp, dest)
    } finally {
      try {
        fs.unlinkSync(tmp)
      } catch {}
    }
  }
  link('kin-worker', workerBin)
  link('kin-kernel', kernelBin)
  link('kin-oauth-auth', oauthAuthBin)
  return dir
}

/** Re-point an existing staging dir after host binaries were replaced (e.g. on control start). */
export function refreshSlotGuestBinDir(projectRoot) {
  if (!projectRoot || !fs.existsSync(slotGuestBinDir(projectRoot))) return null
  return ensureSlotGuestBinDir(projectRoot, { workerBin: WORKER_BIN, kernelBin: kernelBinPath() || null })
}

/**
 * Mount the slot guest bin staging dir so replacing files on the host is visible inside the
 * container without recreate (single-file bind mounts pin the old inode).
 */
export function slotGuestBinMountArgs({
  workerBin,
  kernelBin,
  oauthAuthBin,
  guestBinDir,
  hostOf = (p) => p,
  projectRoot,
}) {
  const helper = oauthAuthBin || (projectRoot ? oauthAuthBinPath(projectRoot) : null)
  const availableHelper = helper && fs.existsSync(helper) ? helper : null
  const bins = [workerBin, kernelBin, availableHelper].filter(Boolean)
  if (!bins.length) return []
  if (projectRoot) {
    const stage = ensureSlotGuestBinDir(projectRoot, { workerBin, kernelBin, oauthAuthBin: availableHelper })
    return ['-v', `${hostOf(stage)}:${guestBinDir}:ro`]
  }
  const args = []
  if (workerBin) args.push('-v', `${hostOf(workerBin)}:${guestBinDir}/kin-worker:ro`)
  if (kernelBin) args.push('-v', `${hostOf(kernelBin)}:${guestBinDir}/kin-kernel:ro`)
  if (availableHelper) args.push('-v', `${hostOf(availableHelper)}:${guestBinDir}/kin-oauth-auth:ro`)
  return args
}

export const REGULAR_ETC_TARGETS_LABEL = 'org.vm2api.regular-etc-targets'
export const DOCKER_HOME_TMPFS_OPTS = 'rw,noexec,nosuid,nodev,mode=0755,size=4m'

function regularNonSymlinkFile(filePath) {
  try {
    const st = fs.lstatSync(filePath)
    return !st.isSymbolicLink() && st.isFile()
  } catch {
    return false
  }
}

export function dockerImageHasRegularEtcTargets(image, { run = sh } = {}) {
  const ref = String(image || '').trim()
  if (!ref) return false
  const res = run(
    ['docker', 'image', 'inspect', '--format', `{{index .Config.Labels "${REGULAR_ETC_TARGETS_LABEL}"}}`, ref],
    { timeout: 5_000 },
  )
  return res.ok === true && String(res.stdout || '').trim() === '1'
}

/** Read-only persona mounts for a non-KVM kin-os container. */
export function computerDockerArgs({ dir, mac, hostOf = (p) => p, regularEtcTargets = false }) {
  const etc = path.join(dir, 'system', 'etc')
  const args = [
    '--mac-address',
    mac,
    '-v',
    `${hostOf(dir)}:/var/lib/kin-persona:ro`,
    '-v',
    `${hostOf(path.join(etc, 'hostname'))}:/etc/hostname:ro`,
    '-v',
    `${hostOf(path.join(etc, 'kin-computer'))}:/etc/kin-computer:ro`,
    '-v',
    `${hostOf(path.join(dir, 'system', 'dmi', 'id'))}:/etc/kin-dmi:ro`,
    '-v',
    `${hostOf(path.join(dir, 'system', 'hardware'))}:/etc/kin-hardware:ro`,
  ]
  if (regularEtcTargets) {
    for (const name of ['os-release', 'localtime', 'timezone']) {
      const src = path.join(etc, name)
      if (regularNonSymlinkFile(src)) {
        args.push('-v', `${hostOf(src)}:/etc/${name}:ro`)
      }
    }
  }
  return args
}

/**
 * Per-slot home / passwd / group mounts and env for local Docker slots.
 * Legacy `kincli` slots keep their historical `/home/kincli` bind with zero extra tmpfs/passwd mounts.
 * Custom-username slots shadow `/home` via tmpfs, nest `cli-home` at `/home/<user>`, and bind `:ro`
 * runtime-etc `{passwd,group}` mapping the actual `--user uid:gid` to `<username>`.
 */
export function dockerSlotUserArgs({
  vm,
  home,
  projectRoot,
  uid,
  gid,
  hostOf = (p) => p,
  ensurePasswdFiles = ensureDockerSlotPasswdFiles,
  runtimeEtcDirOf = slotComputerRuntimeEtcDir,
}) {
  const user = slotUser(vm)
  const userHome = slotHome(vm)
  const claudeDir = slotClaudeDir(vm)
  const customUser = isCustomSlotUser(vm)
  const mountArgs = []
  if (customUser) {
    mountArgs.push('--tmpfs', `/home:${DOCKER_HOME_TMPFS_OPTS}`)
    mountArgs.push('-v', `${hostOf(home)}:${userHome}`)
    if (projectRoot && vm?.id) {
      ensurePasswdFiles(projectRoot, vm, { uid, gid })
      const runtimeEtcDir = runtimeEtcDirOf(projectRoot, vm.id)
      mountArgs.push(
        '-v',
        `${hostOf(path.join(runtimeEtcDir, 'passwd'))}:/etc/passwd:ro`,
        '-v',
        `${hostOf(path.join(runtimeEtcDir, 'group'))}:/etc/group:ro`,
      )
    }
  } else {
    mountArgs.push('-v', `${hostOf(home)}:/home/kincli`)
  }
  const envArgs = [
    '-e',
    `HOME=${userHome}`,
    '-e',
    `USER=${user}`,
    '-e',
    `LOGNAME=${user}`,
    '-e',
    `CLAUDE_CONFIG_DIR=${claudeDir}`,
  ]
  return { user, userHome, claudeDir, customUser, mountArgs, envArgs }
}

/** Test seam: kvm `docker run` argv (including `docker`). */
export function verifyLocalKvmKernelTrack(projectRoot, vm, options = {}) {
  const track = resolveKvmKernelTrack({ vm, ...options })
  if (track !== KVM_KERNEL_TRACK_CUSTOM) {
    return { ok: true, track }
  }
  const osAssetsHost = resolveHostCragDebian13OsDir(projectRoot, {
    osAssetsHostDir: options.osAssetsHostDir,
  })
  if (!osAssetsHost) {
    return {
      ok: false,
      code: 'kvm_custom_kernel_missing',
      track,
      error: 'KIN_KVM_KERNEL_TRACK=custom requires local crag-debian13 OS assets directory',
    }
  }
  return verifyKvmKernelTrackFiles(osAssetsHost, { vm, ...options })
}

export function buildKvmRunArgs({
  vm,
  name,
  image,
  hostName,
  network,
  // Set for a shared-network VM: the helper's route table is keyed on this
  // exact address, so it cannot be left to Docker.
  ip = '',
  memory,
  accel,
  uid,
  gid,
  home,
  runDir,
  kvmDir,
  workerBin,
  kernelBin,
  shares = 'home,run',
  hostOf = (p) => p,
  projectRoot,
  routing = {},
  kvmMode,
  runtimeMode,
  vsockCid,
  vsockPort = DEFAULT_KVM_VSOCK_PORT,
  agentVsockPort = DEFAULT_KVM_AGENT_VSOCK_PORT,
  vhostVsockAvailable,
  vsockDeviceAvailable,
  appArmorEnabled,
  storeMode = DEFAULT_KVM_STORE_MODE,
  sharedStoreHostDir = '',
  osAssetsHostDir = '',
  storeBlkImage = '',
  agentToken = '',
  vsockLeaseFile = '',
  kernelTrack = '',
}) {
  const slotName = displayName(vm.id)
  const mem = kvmContainerMemory(memory)
  const memMb = memoryMiB(memory)
  const machineId = String(vm.fingerprint?.guest_machine_id || vm.fingerprint?.machine_id || '').trim()
  const smbios = readFingerprintSmbios(kvmDir)
  const customKvm = isCustomKvmMode({ vm, kvmMode, runtimeMode })
  const hasVhostVsock =
    customKvm &&
    accel === 'kvm' &&
    (typeof vhostVsockAvailable === 'boolean' ? vhostVsockAvailable : isVhostVsockUsable())
  let resolvedCid = Number.isInteger(vsockCid) && vsockCid >= 1000 ? vsockCid : null
  if (hasVhostVsock && resolvedCid == null && (vsockLeaseFile || projectRoot)) {
    const alloc = allocateCid(vm.id, { leaseFile: vsockLeaseFile || undefined, projectRoot })
    if (alloc.ok) resolvedCid = alloc.cid
  }
  const vsockActive = hasVhostVsock && resolvedCid != null
  let resolvedAgentToken = String(agentToken || '')
    .trim()
    .toLowerCase()
  if (customKvm && !resolvedAgentToken && kvmDir && fs.existsSync(kvmDir)) {
    resolvedAgentToken = ensureSlotAgentToken(kvmDir)
  }
  const env = kvmEnvPairs(vm, { uid, gid, memMb, accel, hostName, machineId, shares, smbios, routing })
  if (isNativeMultisessionSlot(vm, routing)) {
    const limits = slotCreationLimits(vm, routing)
    env.push(`CRAG_SHM_PROFILE=${NATIVE_MULTISESSION_PROFILE}`)
    if (limits.memoryHighMiB) env.push(`CRAG_MEMORY_HIGH_MIB=${limits.memoryHighMiB}`)
  }
  const customMounts = []
  if (customKvm) {
    const resolvedStoreMode = String(storeMode || process.env.KIN_KVM_STORE_MODE || DEFAULT_KVM_STORE_MODE).trim()
    const resolvedStoreBlk = String(storeBlkImage || process.env.KIN_KVM_STORE_BLK_IMAGE || '').trim()
    const guestUser = slotUser(vm, { kvmMode, runtimeMode })
    const guestIds = slotGuestUidGid(vm, { kvmMode, runtimeMode })
    const kernelAssets = resolveKvmKernelAssets(CUSTOM_OS_ASSETS_GUEST_DIR, {
      vm,
      ...(kernelTrack ? { kernelTrack } : {}),
    })
    env.push(
      `KIN_KVM_MODE=${KVM_MODE_CUSTOM_EROFS}`,
      `KIN_SLOT_USER=${guestUser}`,
      `KIN_SLOT_UID=${guestIds.uid}`,
      `KIN_SLOT_GID=${guestIds.gid}`,
      `KIN_KVM_KERNEL_TRACK=${kernelAssets.track}`,
      `KIN_KVM_VSOCK_PORT=${Number(vsockPort || DEFAULT_KVM_VSOCK_PORT)}`,
      `KIN_KVM_AGENT_VSOCK_PORT=${Number(agentVsockPort || DEFAULT_KVM_AGENT_VSOCK_PORT)}`,
      `KIN_KVM_STORE_MODE=${resolvedStoreMode}`,
      `KIN_KVM_STORE_DIR=${CUSTOM_OS_STORE_GUEST_DIR}`,
      'KIN_KVM_SMBIOS_ARGS_FILE=/slot/kvm/fingerprint/qemu-smbios.args',
      'KIN_KVM_HW_PLAN_FILE=/slot/kvm/fingerprint/hardware.json',
      'KIN_KVM_AGENT_SOCK=/slot/kvm/agent.sock',
      'KIN_KVM_KERNEL_SOCK=/slot/run/kernel.sock',
    )
    if (vsockActive) {
      env.push(`KIN_KVM_VSOCK_CID=${resolvedCid}`)
    }
    if (resolvedStoreBlk) {
      env.push(`KIN_KVM_STORE_BLK_IMAGE=${resolvedStoreBlk}`)
    }
    if (resolvedAgentToken) {
      env.push(`KIN_AGENT_TOKEN=${resolvedAgentToken}`)
    }
    const storeHost = resolveHostSharedStoreDir(projectRoot, { sharedStoreHostDir })
    const autoCreateStore = Boolean(projectRoot && storeHost && !sharedStoreHostDir && isCragDebian13Kernel(vm?.kernel))
    if (storeHost && (sharedStoreHostDir || fs.existsSync(storeHost) || autoCreateStore)) {
      if (projectRoot && (fs.existsSync(storeHost) || autoCreateStore)) {
        try {
          syncSharedStoreCrag(projectRoot, {
            sharedStoreHostDir: storeHost,
            arch: cragSlotArch(projectRoot, vm),
            createIfMissing: autoCreateStore,
          })
        } catch {}
        if (fs.existsSync(storeHost)) {
          try {
            syncSharedStoreGuestBins(projectRoot, {
              sharedStoreHostDir: storeHost,
              ...(workerBin ? { workerBin } : {}),
            })
          } catch {}
        }
      }
      if (sharedStoreHostDir || fs.existsSync(storeHost)) {
        customMounts.push('-v', `${hostOf(storeHost)}:${CUSTOM_OS_STORE_GUEST_DIR}:ro`)
      }
    }
    const osAssetsHost = resolveHostCragDebian13OsDir(projectRoot, { osAssetsHostDir })
    const explicitOsAssets = Boolean(String(osAssetsHostDir || '').trim())
    const hasOsCoreAssets =
      Boolean(osAssetsHost) &&
      fs.existsSync(path.join(osAssetsHost, CUSTOM_OS_EROFS_FILENAME)) &&
      fs.existsSync(path.join(osAssetsHost, kernelAssets.kernelFilename))
    if (osAssetsHost && (explicitOsAssets || hasOsCoreAssets)) {
      // Mount under a dedicated read-only path so `/opt/kin-kvm/guest` inside the runner image is never shadowed.
      customMounts.push('-v', `${hostOf(osAssetsHost)}:${CUSTOM_OS_ASSETS_GUEST_DIR}:ro`)
      env.push(
        `KIN_KVM_EROFS_IMAGE=${CUSTOM_OS_ASSETS_GUEST_DIR}/${CUSTOM_OS_EROFS_FILENAME}`,
        `KIN_KVM_KERNEL=${kernelAssets.kernelPath}`,
      )
      if (
        kernelAssets.track === KVM_KERNEL_TRACK_CUSTOM ||
        fs.existsSync(path.join(osAssetsHost, kernelAssets.initrdFilename))
      ) {
        env.push(`KIN_KVM_INITRD=${kernelAssets.initrdPath}`)
      }
    }
  }
  const hasVsockDevice =
    vsockActive && (typeof vsockDeviceAvailable === 'boolean' ? vsockDeviceAvailable : fs.existsSync('/dev/vsock'))
  const capAdd = KVM_CAPS.flatMap((cap) => ['--cap-add', cap])
  const device = [
    ...(accel === 'kvm' ? ['--device', '/dev/kvm'] : []),
    ...(vsockActive ? ['--device', '/dev/vhost-vsock'] : []),
    ...(hasVsockDevice ? ['--device', '/dev/vsock'] : []),
  ]
  return [
    'docker',
    'run',
    '-d',
    '--name',
    name,
    '--hostname',
    hostName,
    '--network',
    network,
    ...(ip ? ['--ip', ip] : []),
    '--restart',
    slotRestartPolicy(vm, routing),
    '--stop-timeout',
    '30',
    '--memory',
    mem,
    '--memory-swap',
    mem,
    '--pids-limit',
    String(slotCreationLimits(vm, routing).pids),
    '--security-opt',
    'no-new-privileges',
    ...kvmVsockSecurityArgs({ vsockActive, appArmorEnabled }),
    '--cap-drop',
    'ALL',
    ...capAdd,
    ...device,
    '--label',
    'kin.vm=1',
    '--label',
    `kin.vm.id=${vm.id}`,
    '--label',
    `kin.vm.name=${slotName}`,
    '--label',
    `kin.vm.os=${vm.kernel}`,
    '--label',
    'kin.vm.runtime=kvm',
    '-v',
    `${hostOf(home)}:/slot/home`,
    '-v',
    `${hostOf(runDir)}:/slot/run`,
    '-v',
    `${hostOf(kvmDir)}:/slot/kvm`,
    ...customMounts,
    ...slotGuestBinMountArgs({
      workerBin,
      kernelBin,
      guestBinDir: '/opt/kin-guest/usr/local/bin',
      hostOf,
      projectRoot,
    }),
    ...env.flatMap((pair) => ['-e', pair]),
    ...(process.env.KIN_VM_HOST_GATEWAY === '1' ? ['--add-host', 'host.docker.internal:host-gateway'] : []),
    '--dns',
    '8.8.8.8',
    '--dns-opt',
    'use-vc',
    image,
  ]
}

/** Profile-specific env vars for CRAG `native_multisession` slots (default for CRAG v2 unless opted out). */
export function cragSlotProfileEnvArgs(vm, routing = {}, options = null) {
  if (isCodexVm(vm) || !isNativeMultisessionSlot(vm, routing, options)) return []
  const limits = slotCreationLimits(vm, routing, options)
  return [
    '-e',
    `CRAG_SHM_PROFILE=${NATIVE_MULTISESSION_PROFILE}`,
    ...(limits.memoryHighMiB ? ['-e', `CRAG_MEMORY_HIGH_MIB=${limits.memoryHighMiB}`] : []),
  ]
}

/** Creation-only resources: restarting an existing container does not change its limits. */
export function dockerSlotResourceArgs(vm, routing, options = null) {
  const { memory, pids, memoryHigh } = slotCreationLimits(vm, routing, options)
  const cpus = slotDockerCpus(vm)
  return [
    '--memory',
    memory,
    '--memory-swap',
    memory,
    ...(memoryHigh ? ['--memory-reservation', memoryHigh] : []),
    '--pids-limit',
    String(pids),
    ...(cpus > 0 ? ['--cpus', String(cpus)] : []),
  ]
}

/**
 * Before `docker start` on a stopped custom KVM container, check its baked `KIN_KVM_VSOCK_CID`
 * against the host lease table: restore the lease if free, or force container recreate if another
 * live slot now owns that CID.
 */
export function reconcileStoppedKvmContainerCid(
  vmId,
  container,
  { projectRoot, leaseFile, run = sh, isPidAlive } = {},
) {
  const env = readDockerContainerEnv(container, { run })
  const bakedCid = Number(env?.KIN_KVM_VSOCK_CID)
  if (!Number.isInteger(bakedCid) || bakedCid < 1000 || bakedCid > 65535) {
    return { ok: true, needsRecreate: false, cid: null }
  }
  const claimed = claimExistingCid(vmId, bakedCid, { projectRoot, leaseFile, isPidAlive })
  if (claimed.ok) {
    return { ok: true, needsRecreate: false, cid: bakedCid, restored: claimed.restored }
  }
  return {
    ok: false,
    needsRecreate: true,
    cid: bakedCid,
    code: claimed.code,
    error: claimed.error,
  }
}

/**
 * Reconcile a custom KVM CID lease immediately after `docker run` / `docker start`:
 * bind the live container PID on success, or release an unowned/exited lease on start failure.
 */
export function finalizeKvmCidAfterStart(
  vmId,
  { ok, pid = 0, bakedCid = null, projectRoot, leaseFile, isPidAlive } = {},
) {
  if (!ok) {
    return releaseCid(vmId, { projectRoot, leaseFile, verifyExited: true, isPidAlive })
  }
  if (!Number.isInteger(pid) || pid <= 0) {
    return { ok: false, code: 'vsock_cid_missing_pid', vmId }
  }
  if (Number.isInteger(bakedCid) && bakedCid >= 1000 && bakedCid <= 65535) {
    return claimExistingCid(vmId, bakedCid, { projectRoot, leaseFile, ownerPid: pid, isPidAlive })
  }
  return attachCidOwnerPid(vmId, pid, { projectRoot, leaseFile })
}

export async function startVmRuntime(vm, projectRoot, { recreate = false, routing, accel, useInstalledCrag } = {}) {
  if (usesHostCodexRuntime(vm)) {
    const runtime = isHostRuntime(vm)
      ? { ...(vm.runtime || {}), type: RUNTIME_HOST, stopped: false }
      : vm.runtime || { type: RUNTIME_HOST, stopped: false }
    return { ok: true, action: 'host-ready', host: true, runtime }
  }
  const resolvedRouting = resolveSlotRouting(projectRoot, routing)
  return withCragRuntimeAdmission(vm, projectRoot, { routing: resolvedRouting, action: 'start' }, () =>
    startVmRuntimeAdmitted(vm, projectRoot, { recreate, routing: resolvedRouting, accel, useInstalledCrag }),
  )
}

// The installer restores a known-good package and selector before rollback. The
// license check authenticates that installed tree; the download cache may now hold different bytes.
export function inspectInstalledCragEntry(projectRoot, vm) {
  const failure = { ok: false, code: 'crag_v2_package_missing', error: 'Installed CRAG package or selector is missing' }
  try {
    const installed = installedCragV2Root(projectRoot, vm)
    if (!installed) return failure
    const wrapper = path.join(path.dirname(installed), 'kin-kernel')
    const stat = fs.lstatSync(wrapper)
    if (stat.isFile() && stat.mode & 0o111 && fs.readFileSync(wrapper, 'utf8') === cragV2KernelWrapperScript()) {
      return { ok: true, wrapper: true }
    }
  } catch {}
  return failure
}

async function startVmRuntimeAdmitted(
  vm,
  projectRoot,
  { recreate, routing: resolvedRouting, accel, useInstalledCrag },
) {
  const dataplane = resolveKernelDataplane(vm, resolvedRouting)
  const preserveCrag = dataplane === 'crag' && (useInstalledCrag === true || vm.kernel_installation?.kernel === 'crag')
  let installedDir = ''
  if (preserveCrag) {
    const installed = inspectInstalledCragEntry(projectRoot, vm)
    if (!installed.ok) return installed
    if (isCustomOsSlot(vm) && !vm.node_id) {
      const storeHost = resolveHostSharedStoreDir(projectRoot, { storeArch: cragSlotArch(projectRoot, vm) })
      const autoCreateStore = Boolean(storeHost && isCragDebian13Kernel(vm.kernel))
      if (storeHost && (fs.existsSync(storeHost) || autoCreateStore)) {
        const slotArch = cragSlotArch(projectRoot, vm)
        installedDir = installedCragV2Root(projectRoot, vm)
        const currentStoreDir = fs.existsSync(storeHost) ? resolveSharedStoreCragCurrentDir(storeHost) : ''
        const storeSource = useInstalledCrag === true ? installedDir : currentStoreDir || installedDir
        const needsStoreSync =
          Boolean(storeSource) &&
          (!currentStoreDir ||
            !resolveSharedStoreClaudeCurrentBin(storeHost) ||
            sharedStoreCragWouldChange(storeSource, storeHost, slotArch, {
              allowUnbundledStore: true,
              sharedClaudeStoreRoot: storeHost,
            }))
        if (needsStoreSync) {
          const seeded = syncSharedStoreCrag(projectRoot, {
            arch: slotArch,
            srcDir: storeSource,
            allowUnbundledStore: true,
            allowPreviousClaude: true,
            createIfMissing: autoCreateStore,
          })
          if (!seeded.ok) return seeded
        }
      }
    }
  }
  const licensed = checkCragLicense(projectRoot, vm, resolvedRouting)
  if (!licensed.ok) return licensed
  if (licensed.license?.scope === 'kernel') await projectCragUniversalVm(projectRoot, vm)
  const kvm = isKvmRuntime(vm)
  if (!kvm) slotDockerCpus(vm) // reject corrupt persisted quotas before any lifecycle changes
  let accelOpt = accel
  if (kvm && accelOpt !== 'kvm' && accelOpt !== 'tcg') {
    accelOpt = vm.runtime?.accel
    if (accelOpt !== 'kvm' && accelOpt !== 'tcg') {
      const probe = await probeLocalKvm({ routing: resolvedRouting })
      if (!probe.ok) return { ok: false, code: 'kvm_unavailable', error: probe.error || '本机不支持 KVM' }
      accelOpt = probe.accel
    }
  }
  const name = containerName(vm.id)
  const slotName = displayName(vm.id)
  let host = String(vm.fingerprint?.hostname || '').trim() || slotName
  const kernel = vm.kernel && OS_CATALOG[vm.kernel] ? vm.kernel : 'ubuntu-24.04'
  vm.kernel = kernel
  const zone = validTimezone(vm.timezone)
  if (zone) vm.timezone = zone
  vm.locale = vm.locale || STANDARD_LOCALE
  const mem = slotMemory(vm, resolvedRouting)
  // A slot resized in place keeps booting the exact base image it was created on
  // (vm.machine.kvm_image_id): a different backing image can reset its qcow overlay.
  const pinnedKvmImage =
    kvm && !vm.node_id && /^sha256:[a-f0-9]{64}$/.test(String(vm.machine?.kvm_image_id || ''))
      ? vm.machine.kvm_image_id
      : null
  const nativeCrag = !kvm && !vm.node_id && dataplane === 'crag' && cragSlotArch(projectRoot, vm) === 'arm64'
  if (nativeCrag && kernel === 'archlinux') {
    return { ok: false, code: 'slot_image_missing', error: 'Arch Linux 缺少 ARM64 镜像，请选择 Debian 或 Ubuntu' }
  }
  const image = pinnedKvmImage || (kvm ? kvmImageForKernel(kernel) : dockerGuestImage(kernel, nativeCrag))
  const home = path.join(projectRoot, 'vms', vm.id, 'cli-home')
  fs.mkdirSync(home, { recursive: true })
  try {
    ensureSlotClaudeOwnership(home, runtimeUidNum(vm), Number(GID))
  } catch (error) {
    if (!kvm) throw error
  }

  const proxy = ensureOuterSocks(vm)
  if (!proxy.ok) return proxy
  // A shared-mode VM is routed through its node's one helper, and comes back
  // with the address it must be attached at. It is written onto the VM before
  // slotNetworkArgs reads it below, and carried across refreshes by
  // runtimePatch; the caller persists the VM as it already does.
  const eg = isSharedModeVm(vm)
    ? await ensureSharedEgressForVm(projectRoot, vm)
    : await ensureProxyEgress(projectRoot, vm.proxy)
  if (!eg.ok) return eg
  if (eg.ip) vm.runtime = { ...vm.runtime, egress_mode: 'shared', shared_ip: eg.ip }
  if (!eg.network && !eg.name) return { ok: false, error: 'egress network missing; refusing host fallback' }

  let existing = inspectContainer(name)
  if (kvm && existing) {
    ensureKvmMachineRecord(vm, { projectRoot, containerName: name, run: sh, persist: true })
  }
  const restartPolicy = updateSlotRestartPolicy(existing, slotRestartPolicy(vm, resolvedRouting), sh)
  if (!restartPolicy.ok) return { ok: false, error: restartPolicy.stderr || 'slot restart policy update failed' }
  const paths = workerPaths(projectRoot, vm.id, vm)
  let replace =
    recreate ||
    (nativeCrag && existing && existing.image !== image) ||
    existing?.restarting ||
    (existing?.running && !slotKernelAlive(existing, paths, vm)) ||
    codexContainerStale(existing, vm) ||
    nativeSlotSandboxNeedsRecreate(existing, vm, resolvedRouting) ||
    kvmVsockSandboxNeedsRecreate(existing, vm, { accel: accelOpt })
  // A valid host permit still needs the shared entitlement inside the slot.
  // Docker start cannot add bind mounts to an existing stopped container.
  if (!replace && existing && !existing.running && !kvm && !vm.node_id && licensed.license?.scope === 'host') {
    try {
      replace = !hasCragHostMount(projectRoot, name)
    } catch {
      return { ok: false, code: 'crag_host_mount_inspect_failed', error: '无法确认 Docker 槽的 CRAG 宿主授权挂载' }
    }
  }
  // Node restart / 开机 must not bounce a live slot with a healthy worker.
  if (existing?.running && !replace) {
    runtimePatch(vm, existing, {
      worker_socket: paths.socket,
      worker_run_dir: paths.runDir,
      worker_token_file: paths.token,
      kernel_socket: paths.kernelSocket,
      memory: mem,
      routing: resolvedRouting,
      ...(kvm ? { accel: accelOpt || vm.runtime?.accel } : {}),
    })
    return { ok: true, action: 'already-running', runtime: vm.runtime }
  }
  const codex = isCodexVm(vm)
  if (!codex && !preserveCrag) {
    try {
      const laid = materializeResolvedKernel(projectRoot, vm, {
        uid: runtimeUidNum(vm),
        gid: Number(GID),
        routing: resolvedRouting,
      })
      if ((dataplane === 'crag' || kvm) && laid?.ok === false) return laid
    } catch (error) {
      if (dataplane === 'crag' || kvm) {
        return { ok: false, code: 'dataplane_materialize_failed', error: String(error?.message || error) }
      }
    }
  }
  const wrapKernel = path.join(home, '.kin', 'kin-kernel')
  const kernelBin = kernelBinPath()
  const mountKernel = !codex && !!kernelBin && fs.existsSync(kernelBin)
  if (!codex && !fs.existsSync(wrapKernel) && !mountKernel) {
    return { ok: false, error: 'kin-kernel missing; wrap CLI sample not materialized' }
  }

  let worker
  try {
    worker = writeWorkerFiles(vm, projectRoot, { transparent: true, routing: resolvedRouting, accel: accelOpt })
  } catch (error) {
    return { ok: false, error: String(error.message || error) }
  }
  try {
    fs.chownSync(home, runtimeUidNum(vm), Number(GID))
  } catch {}

  const localImageId = !pinnedKvmImage && existing && !existing.running ? resolveLocalImageId(image) : null
  let replaceContainer =
    shouldReplaceSlotContainer({
      existing,
      recreate: replace,
      network: slotNetworkForVm(vm),
      image,
      imageId: localImageId,
      runtime: runtimeKind(vm),
    }) ||
    (kvm &&
      existing &&
      (kvmContainerEnvIncomplete(name, { run: sh }) ||
        kvmContainerDiskDrift(vm, name, { routing: resolvedRouting, run: sh })))
  let stoppedCidCheck = null
  if (!replaceContainer && kvm && existing && !existing.running && isCustomKvmMode({ vm })) {
    try {
      stoppedCidCheck = reconcileStoppedKvmContainerCid(vm.id, name, { projectRoot, run: sh })
      if (stoppedCidCheck.needsRecreate) replaceContainer = true
    } catch {
      replaceContainer = true
    }
  }
  const hostOf = (p) => toHostPath(p, { projectRoot })
  let activeCragCaps
  let customMounts = []
  if (replaceContainer || !existing) {
    if (pinnedKvmImage) {
      const pinned = sh(['docker', 'image', 'inspect', pinnedKvmImage], { timeout: 15_000 })
      if (!pinned.ok || imagePlatform(pinned.stdout) !== 'linux/amd64')
        return { ok: false, code: 'kvm_pinned_image_missing', error: '槽位锁定的基础镜像不存在' }
    } else {
      const img = await ensureSlotImage(kernel, { projectRoot, runtime: runtimeKind(vm), nativeCrag })
      if (!img.ok) return img
    }
    // Validate and retain the exact bind arguments before removing the old container.
    if (!kvm && !codex && dataplane === 'crag') {
      activeCragCaps = activeCragManifestForSlot(projectRoot, vm, home)?.capabilities
      try {
        customMounts = cragCustomOsDockerMountArgs(vm, {
          routing: resolvedRouting,
          projectRoot,
          hostOf,
          storeSource: useInstalledCrag === true ? installedDir : '',
          followCurrentCrag: preserveCrag && useInstalledCrag !== true,
          capabilities: activeCragCaps,
        })
      } catch (error) {
        return { ok: false, code: error.code || 'shared_store_sync_failed', error: '无法准备 CRAG 共享目录挂载' }
      }
    }
  }
  if (replaceContainer) {
    // Container only. Host bind mounts (cli-home, run, kvm/, machine-id) stay.
    const removed = sh(['docker', 'rm', '-f', name])
    if (!removed.ok && existing) return { ok: false, error: removed.stderr || 'docker rm failed' }
    existing = null
  }
  if (existing?.running) {
    const chownErr = applyKvmBindChown(name, vm)
    if (chownErr) return chownErr
    runtimePatch(vm, existing, { ...workerRuntimeExtra(worker), memory: mem, routing: resolvedRouting })
    return { ok: true, action: 'already-running', runtime: vm.runtime }
  }
  if (kvm && isCustomKvmMode({ vm })) {
    const trackCheck = verifyLocalKvmKernelTrack(projectRoot, vm)
    if (!trackCheck.ok) {
      return {
        ok: false,
        code: trackCheck.code || 'kvm_custom_kernel_missing',
        error: trackCheck.error || 'custom KVM kernel verification failed',
      }
    }
  }
  if (existing) {
    const r = sh(['docker', 'start', name])
    if (!r.ok) {
      if (kvm && isCustomKvmMode({ vm }) && stoppedCidCheck?.cid != null) {
        try {
          finalizeKvmCidAfterStart(vm.id, { ok: false, projectRoot })
        } catch {}
      }
      return { ok: false, error: r.stderr || 'docker start failed' }
    }
    const startedInfo = inspectContainer(name)
    if (kvm && isCustomKvmMode({ vm })) {
      try {
        finalizeKvmCidAfterStart(vm.id, {
          ok: true,
          pid: startedInfo?.pid || 0,
          bakedCid: stoppedCidCheck?.cid ?? null,
          projectRoot,
        })
      } catch {}
    }
    const chownErr = applyKvmBindChown(name, vm)
    if (chownErr) return chownErr
    runtimePatch(vm, startedInfo, { ...workerRuntimeExtra(worker), memory: mem, routing: resolvedRouting })
    return { ok: true, action: 'started', runtime: vm.runtime }
  }

  if (!shouldPublishComputer(existing)) {
    return { ok: false, error: 'refusing to publish a new computer onto an existing container' }
  }
  let computer
  try {
    computer = ensureSlotComputer(projectRoot, vm)
    rememberComputer(projectRoot, vm, computer)
    try {
      syncSlotIdentityTimezoneAndPreset(projectRoot, vm)
    } catch {}
  } catch (e) {
    return { ok: false, error: e.message || 'computer identity failed' }
  }
  if (!kvm && !computer?.mac) return { ok: false, error: 'computer MAC missing' }
  host = computer.hostname

  try {
    fs.rmSync(worker.socket, { force: true })
  } catch {}
  // Creating a new runner: a leftover relay sock would block socat bind.
  try {
    fs.rmSync(worker.kernelSocket, { force: true })
  } catch {}
  const machineIdFile = ensureGuestMachineIdFile(projectRoot, vm)
  const slotNet = slotNetworkArgs(vm)
  if (!slotNet.ok) return slotNet
  const netName = slotNet.network
  if (netName === 'host' || netName === 'bridge') {
    return { ok: false, error: 'bound SOCKS5 network required; refusing host/bridge fallback' }
  }

  let args
  if (kvm) {
    const kvmDir = path.join(projectRoot, 'vms', vm.id, 'kvm')
    fs.mkdirSync(kvmDir, { recursive: true, mode: 0o700 })
    try {
      fs.chownSync(kvmDir, runtimeUidNum(vm), Number(GID))
    } catch {}
    args = buildKvmRunArgs({
      vm,
      name,
      image,
      hostName: host,
      network: netName,
      ip: slotNet.ip || '',
      memory: mem,
      accel: accelOpt,
      uid: runtimeUidNum(vm),
      gid: Number(GID),
      home,
      runDir: worker.runDir,
      kvmDir,
      workerBin: fs.existsSync(WORKER_BIN) ? WORKER_BIN : null,
      kernelBin: mountKernel ? kernelBin : null,
      shares: 'home,run',
      hostOf,
      projectRoot,
      routing: resolvedRouting,
    })
  } else {
    const machineMounts = machineIdFile
      ? [
          '-v',
          `${hostOf(machineIdFile)}:/etc/machine-id:ro`,
          '-v',
          `${hostOf(machineIdFile)}:/var/lib/dbus/machine-id:ro`,
        ]
      : []
    if (
      process.platform === 'linux' &&
      !vm.node_id &&
      !codex &&
      resolveKernelDataplane(vm, resolvedRouting) === 'crag' &&
      resolveCragKernelVersion(vm, resolvedRouting) === 'v2'
    ) {
      const directory = cragSubscriptionPublicDirectory(projectRoot)
      fs.mkdirSync(directory, { mode: 0o755, recursive: true })
      if (fs.realpathSync(directory) !== directory) {
        return { ok: false, code: 'crag_subscription_directory_invalid', error: 'Invalid CRAG subscription directory' }
      }
      machineMounts.push('--mount', `type=bind,source=${hostOf(directory)},target=${CRAG_HOST_MOUNT},readonly`)
    }
    const regularEtcTargets = dockerImageHasRegularEtcTargets(image)
    const slotIdentityArgs = dockerSlotUserArgs({
      vm,
      home,
      projectRoot,
      uid: runtimeUidNum(vm),
      gid: Number(GID),
      hostOf,
    })
    const nativeMultisession = !codex && isNativeMultisessionSlot(vm, resolvedRouting, { capabilities: activeCragCaps })
    args = [
      'docker',
      'run',
      ...guestPlatform(nativeCrag),
      '-d',
      '--name',
      name,
      '--hostname',
      host,
      ...slotNet.args,
      '--restart',
      slotRestartPolicy(vm, resolvedRouting),
      ...dockerSlotResourceArgs(vm, resolvedRouting, { capabilities: activeCragCaps }),
      '--user',
      runtimeUser(vm),
      ...(typeof process.getuid === 'function' && process.getuid() === 0
        ? []
        : ['--group-add', String(process.getgid())]),
      '--read-only',
      '--tmpfs',
      `/tmp:rw,noexec,nosuid,size=${nativeMultisession ? '64m' : '32m'}`,
      ...cragDockerSandboxArgs(vm, resolvedRouting, { capabilities: activeCragCaps }),
      '--cap-drop',
      'ALL',
      '--label',
      'kin.vm=1',
      '--label',
      `kin.vm.id=${vm.id}`,
      '--label',
      `kin.vm.name=${slotName}`,
      '--label',
      `kin.vm.os=${kernel}`,
      '--label',
      'kin.vm.runtime=docker',
      ...(codex ? ['--label', `kin.vm.role=${CODEX_SLOT_ROLE}`] : []),
      ...slotIdentityArgs.mountArgs,
      '-v',
      `${hostOf(worker.runDir)}:/run/kin`,
      ...slotGuestBinMountArgs({
        workerBin: fs.existsSync(WORKER_BIN) ? WORKER_BIN : null,
        kernelBin: mountKernel ? kernelBin : null,
        guestBinDir: '/usr/local/bin',
        hostOf,
        projectRoot,
      }),
      ...machineMounts,
      ...computerDockerArgs({ dir: computer.dir, mac: computer.mac, hostOf, regularEtcTargets }),
      ...customMounts,
      ...(customMounts.length ? managedSettingsMountArgs(computer.dir, '', hostOf) : []),
      ...dockerLxcfsMountArgs({ hostOf }),
      ...slotIdentityArgs.envArgs,
      '-e',
      `TZ=${zone || 'UTC'}`,
      '-e',
      `LANG=${vm.locale}`,
      '-e',
      `LC_ALL=${vm.locale}`,
      '-e',
      `KIN_VM_ID=${vm.id}`,
      '-e',
      `KIN_VM_NAME=${slotName}`,
      '-e',
      `KIN_VM_OS=${kernel}`,
      ...cragSlotProfileEnvArgs(vm, resolvedRouting, { capabilities: activeCragCaps }),
      ...(process.env.KIN_VM_HOST_GATEWAY === '1' ? ['--add-host', 'host.docker.internal:host-gateway'] : []),
      '--dns',
      '8.8.8.8',
      '--dns-opt',
      'use-vc',
      '-w',
      slotIdentityArgs.userHome,
      image,
      ...slotContainerCommand(vm, { wrapKernel: fs.existsSync(wrapKernel), routing: resolvedRouting }),
    ]
  }

  const r = sh(args, { timeout: 90_000 })
  if (!r.ok) {
    if (kvm && isCustomKvmMode({ vm })) {
      try {
        finalizeKvmCidAfterStart(vm.id, { ok: false, projectRoot })
      } catch {}
    }
    return { ok: false, error: r.stderr || r.stdout || 'docker run failed' }
  }
  // The container is on the bridge now, so the network can speak for this
  // address and the claim has done its job. Dropping it is tidiness rather
  // than correctness: a claim left behind keeps an address reserved until it
  // expires, which is the safe direction, and readSharedClaims discards
  // expired entries on read.
  if (slotNet.ip) releaseSharedIp(projectRoot, sharedNodeIdForVm(vm), vm.id)
  const startedInfo = inspectContainer(name)
  if (kvm && isCustomKvmMode({ vm })) {
    try {
      finalizeKvmCidAfterStart(vm.id, { ok: true, pid: startedInfo?.pid || 0, projectRoot })
    } catch {}
  }
  const chownErr = applyKvmBindChown(name, vm)
  if (chownErr) return chownErr
  runtimePatch(vm, startedInfo, {
    container_id: r.stdout,
    memory: mem,
    routing: resolvedRouting,
    ...(kvm ? { accel: accelOpt } : {}),
    ...workerRuntimeExtra(worker),
  })
  return { ok: true, action: 'created', runtime: vm.runtime }
}

/** Explicit factory reset / delete only. Never call from Node deploy. */
// For reclaim, the distinction between Docker returning 404 and Docker being unreachable is irreversible.
function confirmVmTeardown(vm, run) {
  const name = containerName(vm.id)
  const inspect = () => run(['docker', 'container', 'inspect', '--format', '{{.Id}}', name], { timeout: 3000 })
  const missing = (r) =>
    !r.ok &&
    r.code === 1 &&
    !r.stdout &&
    [
      `Error: No such container: ${name}`,
      `Error: No such object: ${name}`,
      `Error response from daemon: No such container: ${name}`,
    ].includes(r.stderr?.trim())
  const failure = { ok: false, code: 'vm_teardown_unconfirmed', error: 'Could not confirm Docker container teardown' }
  const before = inspect()
  let action = 'absent'
  if (!missing(before)) {
    if (!before.ok || !/^[a-f0-9]{64}$/.test(before.stdout)) return failure
    const removed = run(['docker', 'rm', '-f', before.stdout], { timeout: 60_000 })
    if (!removed.ok || !missing(inspect())) return failure
    action = 'removed'
  }
  if (vm.runtime) vm.runtime = { ...vm.runtime, pid: null, ip: null, stopped: true, removed: true }
  return { ok: true, action, teardownConfirmed: true, runtime: vm.runtime || null }
}

export function destroyVmRuntime(vm, { requireConfirmation = false, run = sh } = {}) {
  if (!vm?.id) return { ok: false, error: 'vm required' }
  if (isHostRuntime(vm)) {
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
  if (requireConfirmation) return confirmVmTeardown(vm, run)
  const name = containerName(vm.id)
  const info = inspectContainer(name)
  if (!info) {
    if (vm.runtime) vm.runtime = { ...vm.runtime, pid: null, ip: null, stopped: true, removed: true }
    return { ok: true, action: 'absent', runtime: vm.runtime || null }
  }
  const r = sh(['docker', 'rm', '-f', name], { timeout: 60_000 })
  if (!r.ok && inspectContainer(name)) {
    return { ok: false, error: r.stderr || 'docker rm failed' }
  }
  if (vm.runtime) vm.runtime = { ...vm.runtime, pid: null, ip: null, stopped: true, removed: true }
  return { ok: true, action: 'removed', runtime: vm.runtime || null }
}

export function stopVmRuntime(vm, opts = {}) {
  if (isHostRuntime(vm)) {
    const runtime = { ...(vm.runtime || {}), type: RUNTIME_HOST, pid: null, stopped: true }
    vm.runtime = runtime
    return { ok: true, action: 'absent', host: true, runtime }
  }
  const name = containerName(vm.id)
  const outcome = inspectContainerOutcome(name)
  if (outcome.status === 'error') {
    if (usesHostCodexRuntime(vm)) {
      if (vm.runtime) vm.runtime = { ...vm.runtime, pid: null, stopped: true }
      return { ok: true, action: 'absent', host: true, runtime: vm.runtime || null }
    }
    return { ok: false, error: outcome.error }
  }
  if (outcome.status === 'missing') return markVmRuntimeAbsent(vm)
  const info = outcome.container
  // Do not leave a legacy restart policy on a stopped slot that may be reclaimed.
  const restartPolicy = updateSlotRestartPolicy(info, 'no', sh)
  if (!restartPolicy.ok) return { ok: false, error: restartPolicy.stderr || 'slot restart policy update failed' }
  if (!info.running && !info.restarting) {
    runtimePatch(vm, info)
    vm.runtime.stopped = true
    return { ok: true, action: 'already-stopped', runtime: vm.runtime }
  }
  const grace = isKvmRuntime(vm) || info.runtime === 'kvm' ? '30' : '3'
  const argv = ['docker', 'stop', '-t', grace, name]
  if (opts.nonBlockingDocker === true) return stopDockerVmRuntimeAsync(vm, name, argv)
  const r = sh(argv)
  if (!r.ok) return { ok: false, error: r.stderr || 'docker stop failed' }
  return markVmRuntimeStopped(vm, inspectContainer(name))
}

async function stopDockerVmRuntimeAsync(vm, name, argv) {
  const result = await shAsync(argv)
  if (!result.ok) return { ok: false, error: result.stderr || 'docker stop failed' }
  const outcome = inspectContainerOutcome(name)
  if (outcome.status === 'error') return { ok: false, error: outcome.error }
  if (outcome.status === 'missing') return markVmRuntimeAbsent(vm)
  const info = outcome.container
  if (info.running || info.restarting) {
    return { ok: false, code: 'slot_restarted_during_stop', error: '停机期间槽位被重新启动，已放弃本次操作' }
  }
  return markVmRuntimeStopped(vm, info)
}

function markVmRuntimeAbsent(vm) {
  if (vm.runtime) vm.runtime = { ...vm.runtime, pid: null, ip: null, stopped: true }
  return { ok: true, action: 'absent', runtime: vm.runtime || null }
}

function markVmRuntimeStopped(vm, info) {
  runtimePatch(vm, info)
  vm.runtime.stopped = true
  vm.runtime.pid = null
  return { ok: true, action: 'stopped', runtime: vm.runtime }
}
