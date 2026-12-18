/**
 * Host-side Codex kernel lifecycle.
 *
 * Primary path: ABI 2 `--shared` multi-account host daemon on
 * `<vmsDir>/run/codex-shared-kernel.sock` (default, controlled by
 * `KIN_CODEX_KERNEL_MODE=shared|per-slot`, with automatic capability-gated
 * downgrade to ABI 1 per-slot when the binary does not advertise abi >= 2 +
 * multi_account).
 *
 * Single-writer red line: before registering an account on the ABI 2 shared
 * daemon, any residual ABI 1 per-slot process for that account is stopped and
 * awaited so two writers never race on `codex-credentials.json`.
 */
import { execFile, spawn } from 'node:child_process'
import crypto from 'node:crypto'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { promisify } from 'node:util'
import { nodeEgressProxyUrl } from '../cluster/node-egress-socks.mjs'
import { vmNodeId } from '../cluster/placement.mjs'
import { maxRequestBytes, resolveProjectRoot } from '../core/config.mjs'
import { deferUntilExclusive, handoverRole, isOverlap } from '../core/handover.mjs'
import * as unifiedIdentity from '../identity/unified-identity.mjs'
import { computedUpstreamTransport, normalizeCodexRouting } from '../protocol/codex-route.mjs'
import { boundProxyUrl, isLocalEgressProxy, localEgressProxyUrl } from '../vm/egress.mjs'
import { assertProxyAllowed } from '../vm/proxy-policy.mjs'
import {
  clearCodexKernelSocketCache,
  codexKernelHealth,
  codexKernelPaths,
  deleteCodexAccount,
  describeCodexKernel,
  getCachedCodexKernelHealth,
  getCodexKernelInFlight,
  getTotalCodexKernelInFlight,
  healthCodexKernel,
  invalidateCodexKernelHealthCache,
  kernelSupportsSharedAbi2,
  listSharedCodexAccounts,
  ownsCodexKernelInFlight,
  reconcileCodexAccounts,
  recordCodexKernelHealthCache,
  upsertCodexAccount,
} from './codex-kernel-client.mjs'
import { selectedCodexKernel } from './codex-kernel-selection.mjs'

const DEFAULT_HEALTH_CACHE_TTL_MS = 5_000
const DEFAULT_MAX_ACCOUNTS = 1024
const DEFAULT_BREAKER_COOLDOWN_MS = 30_000
const DEFAULT_ACCOUNT_CONCURRENCY = 8
const UUID_V4_RE = /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/i
const UUID_ANY_RE = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i
const SUPPORTED_LINUX_DISTROS = new Set(['debian', 'ubuntu', 'fedora'])

const starts = new Map()
const ensuring = new Map()
const runFile = promisify(execFile)
const ownerHelper = fileURLToPath(new URL('../../../../../scripts/codex-kernel-owner.py', import.meta.url))
const startedMeta = new Map()
const stops = new Map()
const binDigestCache = new Map()
const configWriteCache = new Map()
const latestSlotConfigMeta = new Map()

// Shared ABI 2 state (keyed by shared configPath so tests with isolated temp roots stay clean).
const sharedDaemons = new Map()
const sharedEnsuring = new Map()
const sharedStopping = new Map()
const binSharedCapabilityCache = new Map()
const sharedAccountState = new Map()
let activeSharedKey = null

const supervisorStats = {
  configCacheHits: 0,
  configWrites: 0,
  healthCacheHits: 0,
  healthProbes: 0,
}

export function getCodexKernelMode() {
  const raw = String(process.env.KIN_CODEX_KERNEL_MODE || '')
    .trim()
    .toLowerCase()
  if (raw === 'per-slot' || raw === 'perslot' || raw === 'single' || raw === 'abi1') return 'per-slot'
  return 'shared'
}

export function codexKernelSupervisorStats() {
  return { ...supervisorStats }
}

export function resetCodexKernelSupervisorCachesForTests() {
  configWriteCache.clear()
  binDigestCache.clear()
  latestSlotConfigMeta.clear()
  binSharedCapabilityCache.clear()
  sharedAccountState.clear()
  for (const state of sharedDaemons.values()) {
    state.cachedHealth = null
    state.cachedHealthAt = 0
  }
  invalidateCodexKernelHealthCache()
  supervisorStats.configCacheHits = 0
  supervisorStats.configWrites = 0
  supervisorStats.healthCacheHits = 0
  supervisorStats.healthProbes = 0
}

function effectiveCodexInFlight(vmId) {
  return getCodexKernelInFlight(vmId)
}

// The kernel exits only through config.proxy_url; inherited proxy variables would give it a second, unseen exit.
function kernelEnv(env = process.env) {
  return Object.fromEntries(Object.entries(env).filter(([key]) => !/^(https?|all|no)_proxy$/i.test(key)))
}

function existingBin(candidate) {
  const bin = String(candidate || '').trim()
  if (!bin) return ''
  try {
    fs.accessSync(bin, fs.constants.X_OK)
    return bin
  } catch {
    return ''
  }
}

export function bundledCodexKernelPath() {
  const env = existingBin(process.env.KIN_CODEX_KERNEL_BIN)
  if (env) return env
  const kernel = String(process.env.KIN_KERNEL_BIN || process.env.KIN_API_KERNEL_BIN || '').trim()
  if (kernel) {
    const sibling = existingBin(path.join(path.dirname(kernel), 'kin-codex-kernel'))
    if (sibling) return sibling
  }
  return existingBin(path.join(resolveProjectRoot(), 'bin', 'kin-codex-kernel'))
}

export function codexKernelBinPath() {
  const bin = bundledCodexKernelPath()
  if (getCodexKernelMode() !== 'shared') return bin
  const root = resolveProjectRoot()
  if (!bin || path.resolve(bin) !== path.join(root, 'bin', 'kin-codex-kernel')) return bin
  return selectedCodexKernel(bin, codexKernelBinDigest).bin
}

// Exercise only the local ABI, on a private socket with no registered accounts.
export async function probeCodexKernel(bin) {
  const vmsDir = fs.mkdtempSync(path.join(os.tmpdir(), 'codex-check-'))
  const paths = sharedCodexKernelPaths({ vmsDir })
  let child
  try {
    const { secret } = writeSharedKernelConfig(paths)
    const target = { mode: 'shared', socketPath: paths.socketPath, token: secret }
    child = spawn(bin, ['--shared', paths.configPath], { stdio: 'ignore', env: { PATH: process.env.PATH } })
    await new Promise((resolve, reject) => {
      child.once('error', reject)
      child.once('spawn', resolve)
    })
    if (!(await waitForSharedHealth(target, child, 5000)).ok) return false
    const info = await describeCodexKernel(target, { timeoutMs: 2000 })
    return Number(info.abi ?? info.abi_version) === 2 && kernelSupportsSharedAbi2(info)
  } finally {
    if (child?.pid) await finishCodexRecycle(child, paths.socketPath)
    fs.rmSync(vmsDir, { recursive: true, force: true })
  }
}

function normalizeDistroId(raw) {
  const text = String(raw || '')
    .trim()
    .toLowerCase()
  if (SUPPORTED_LINUX_DISTROS.has(text)) return text
  if (text.includes('ubuntu')) return 'ubuntu'
  if (text.includes('debian')) return 'debian'
  if (text.includes('fedora')) return 'fedora'
  return ''
}

function normalizeSemanticVersionId(raw, distroId) {
  const text = String(raw || '')
    .trim()
    .replace(/^"+|"+$/g, '')
  const match = text.match(/(\d+(?:\.\d+){0,2})/)
  if (match) return match[1]
  if (distroId === 'debian') return '12'
  if (distroId === 'fedora') return '41'
  return '24.04'
}

function fallbackDeriveIdentityFromProfile(profile, fallbackDeviceId = '') {
  if (!profile || typeof profile !== 'object') return null
  const dev = profile.device && typeof profile.device === 'object' ? profile.device : {}
  const installId = String(dev.installation_id || '').trim()
  const deviceId = UUID_ANY_RE.test(installId) ? installId : fallbackDeviceId
  const explicitEnv =
    profile.codex?.client_environment && typeof profile.codex.client_environment === 'object'
      ? profile.codex.client_environment
      : null
  const distroId =
    normalizeDistroId(explicitEnv?.os_release?.id) ||
    normalizeDistroId(dev.os_id || dev.distro || dev.os_name || dev.source_profile) ||
    'ubuntu'
  const versionId = normalizeSemanticVersionId(
    explicitEnv?.os_release?.version_id || dev.os_version || dev.version_id,
    distroId,
  )
  const term = String(explicitEnv?.term || 'xterm-256color').trim() || 'xterm-256color'
  const clientEnvironment = {
    os_release: { id: distroId, version_id: versionId },
    machine: 'x86_64',
    term,
    ...(explicitEnv?.term_program ? { term_program: String(explicitEnv.term_program) } : {}),
    ...(explicitEnv?.term_program_version ? { term_program_version: String(explicitEnv.term_program_version) } : {}),
  }
  const telemetryRuntime = {
    runtime_os: 'linux',
    runtime_os_version: versionId,
    runtime_arch: 'x86_64',
  }
  return { deviceId, clientEnvironment, telemetryRuntime }
}

function resolveProjectRootFromExecOrOpts(execOrVm, opts = {}) {
  if (opts.projectRoot) return String(opts.projectRoot)
  if (opts.vmsDir) return path.dirname(String(opts.vmsDir))
  if (execOrVm?.projectRoot) return String(execOrVm.projectRoot)
  if (execOrVm?.homeDir) {
    // <projectRoot>/vms/<id>/cli-home -> <projectRoot>
    return path.dirname(path.dirname(path.dirname(execOrVm.homeDir)))
  }
  const envRoot = String(process.env.KIN_PROJECT_ROOT || '').trim()
  return envRoot || process.cwd()
}

function resolveVmsDir(opts = {}, execOrVm = null) {
  if (opts.vmsDir) return path.resolve(String(opts.vmsDir))
  if (opts.projectRoot) return path.join(path.resolve(String(opts.projectRoot)), 'vms')
  if (execOrVm?.homeDir) {
    // <vmsDir>/<id>/cli-home -> <vmsDir>
    return path.dirname(path.dirname(execOrVm.homeDir))
  }
  if (execOrVm?.projectRoot) return path.join(path.resolve(String(execOrVm.projectRoot)), 'vms')
  const envRoot = String(process.env.KIN_PROJECT_ROOT || '').trim()
  return envRoot ? path.join(path.resolve(envRoot), 'vms') : path.resolve('vms')
}

export function sharedCodexKernelPaths(opts = {}, execOrVm = null) {
  const vmsDir = resolveVmsDir(opts, execOrVm)
  const runDir = path.join(vmsDir, 'run')
  const socketPath = opts.socketPath || path.join(runDir, 'codex-shared-kernel.sock')
  const configPath = opts.configPath || path.join(runDir, 'codex-shared-kernel.json')
  const tokenPath = opts.tokenPath || path.join(runDir, 'codex-shared-kernel.token')
  const binStampPath = path.join(runDir, 'codex-shared-kernel.bin')
  return { vmsDir, runDir, socketPath, configPath, tokenPath, binStampPath }
}

function readOrCreateSlotInstallationId(runDir, vm = null, preferredId = '') {
  const preferred = String(preferredId || '').trim()
  if (UUID_ANY_RE.test(preferred)) return preferred
  const installationPath = runDir ? path.join(runDir, 'codex-installation-id') : ''
  let deviceId = ''
  if (installationPath) {
    try {
      deviceId = fs.readFileSync(installationPath, 'utf8').trim()
    } catch (error) {
      if (error.code !== 'ENOENT') throw error
    }
  }
  if (!UUID_V4_RE.test(deviceId)) {
    const vmCandidate = String(vm?.codex?.installation_id || vm?.device_id || '').trim()
    deviceId = UUID_ANY_RE.test(vmCandidate) ? vmCandidate : crypto.randomUUID()
    if (installationPath) {
      fs.mkdirSync(runDir, { recursive: true, mode: 0o700 })
      fs.writeFileSync(installationPath, `${deviceId}\n`, { mode: 0o600 })
    }
  }
  return deviceId
}

function resolveCodexIdentity(projectRoot, vm, opts = {}) {
  const vmId = String(vm?.id || opts?.vmId || '').trim()
  const runDir = projectRoot && vmId ? path.join(projectRoot, 'vms', vmId, 'run') : ''
  const explicit = opts.codexIdentity && typeof opts.codexIdentity === 'object' ? opts.codexIdentity : null
  if (explicit) {
    const deviceId = readOrCreateSlotInstallationId(runDir, vm, explicit.deviceId || explicit.device_id)
    const clientEnvironment = explicit.clientEnvironment || explicit.client_environment || null
    const telemetryRuntime = explicit.telemetryRuntime || explicit.telemetry_runtime || null
    return { deviceId, clientEnvironment, telemetryRuntime }
  }
  let profile = opts.computerProfile && typeof opts.computerProfile === 'object' ? opts.computerProfile : null
  if (!profile && projectRoot && vmId && typeof unifiedIdentity.readComputerProfile === 'function') {
    try {
      profile = unifiedIdentity.readComputerProfile(path.join(projectRoot, 'data', 'computers', vmId))
    } catch {
      profile = null
    }
  }
  if (profile) {
    const existingId = runDir
      ? (() => {
          try {
            return fs.readFileSync(path.join(runDir, 'codex-installation-id'), 'utf8').trim()
          } catch {
            return ''
          }
        })()
      : ''
    const derived =
      typeof unifiedIdentity.deriveCodexIdentityFromComputerProfile === 'function'
        ? unifiedIdentity.deriveCodexIdentityFromComputerProfile(profile, { installationId: existingId })
        : fallbackDeriveIdentityFromProfile(profile, existingId)
    if (derived) {
      const deviceId = readOrCreateSlotInstallationId(runDir, vm, derived.deviceId || derived.device_id)
      return {
        deviceId,
        clientEnvironment: derived.clientEnvironment || derived.client_environment || null,
        telemetryRuntime: derived.telemetryRuntime || derived.telemetry_runtime || null,
      }
    }
  }
  const guest = vm?.runtime
  const telemetryRuntime =
    guest?.identity_collected_at && guest.guest_platform && guest.guest_os_version && guest.guest_arch
      ? {
          runtime_os: guest.guest_platform,
          runtime_os_version: guest.guest_os_version,
          runtime_arch: guest.guest_arch,
        }
      : null
  const deviceId = readOrCreateSlotInstallationId(runDir, vm)
  return { deviceId, clientEnvironment: null, telemetryRuntime }
}

/** Per-hop policy keeps settings live without interrupting another request's kernel. */
export function codexKernelRequestOptions(routing = {}, vm = null, opts = {}) {
  const codex = normalizeCodexRouting(routing.codex)
  const explicitIdentity = opts?.codexIdentity && typeof opts.codexIdentity === 'object' ? opts.codexIdentity : null
  const guest = vm?.runtime
  const guestTelemetry =
    guest?.identity_collected_at && guest.guest_platform && guest.guest_os_version && guest.guest_arch
      ? {
          runtime_os: guest.guest_platform,
          runtime_os_version: guest.guest_os_version,
          runtime_arch: guest.guest_arch,
        }
      : null
  const telemetryRuntime = explicitIdentity?.telemetryRuntime ?? explicitIdentity?.telemetry_runtime ?? guestTelemetry
  const clientEnvironment = explicitIdentity?.clientEnvironment ?? explicitIdentity?.client_environment ?? null
  return {
    upstream_transport: computedUpstreamTransport(routing),
    user_agent: codex.user_agent,
    client_features: codex.client_features.enabled === true,
    analytics: codex.analytics.enabled === true,
    telemetry_runtime: telemetryRuntime,
    ...(clientEnvironment ? { client_environment: clientEnvironment } : {}),
  }
}

function resolveSlotProxy(vm, { proxyUrl, proxyRequired } = {}) {
  assertProxyAllowed(vm?.proxy)
  if (proxyUrl) assertProxyAllowed({ url: proxyUrl })
  const local = isLocalEgressProxy(vm?.proxy)
  const nodeId = vmNodeId(vm)
  // Only a slot on this host treats local egress as the deployment proxy.
  // A node slot is handed that node's forwarder; replacing it would exit from here.
  const hostLocal = local && !nodeId
  // Local egress on a node is that node's own route, reached through the control-plane
  // forwarder. `boundProxyUrl` returns '' for local egress, so without this the kernel
  // gets `proxy_required: true, proxy_url: ''` and rejects the whole batch
  // (`invalid_request: proxy required`). `nodeEgressProxyUrl` throws when the forwarder
  // is not up: fail closed instead of letting the slot exit from the control plane.
  const nodeLocal = local && nodeId && !proxyUrl ? nodeEgressProxyUrl(nodeId) : ''
  const proxy = hostLocal
    ? localEgressProxyUrl()
    : String(proxyUrl || nodeLocal || boundProxyUrl(vm?.proxy) || '').trim()
  // A configured deployment proxy is this slot's exit: fail closed instead of going direct.
  const required = hostLocal ? !!proxy : proxyRequired == null ? !!proxy : !!proxyRequired
  return { proxy, required }
}

export function writeCodexKernelConfig(
  projectRoot,
  vm,
  { token, proxyUrl, proxyRequired, routing, codexIdentity, computerProfile, maxConcurrency } = {},
) {
  if (!projectRoot || !vm?.id) return null
  const { proxy, required } = resolveSlotProxy(vm, { proxyUrl, proxyRequired })
  const runDir = path.join(projectRoot, 'vms', vm.id, 'run')
  const { socketPath: resolvedSocketPath } = codexKernelPaths({
    vmId: vm.id,
    homeDir: path.join(projectRoot, 'vms', vm.id, 'cli-home'),
    vm,
  })
  const socketPath = resolvedSocketPath || path.join(runDir, 'codex-kernel.sock')
  const configPath = path.join(runDir, 'codex-kernel.json')
  const tokenPath = path.join(runDir, 'internal.token')
  const credentialPath = path.join(projectRoot, 'vms', vm.id, 'codex-credentials.json')
  const installationPath = path.join(runDir, 'codex-installation-id')
  const cached = configWriteCache.get(configPath) || null
  const trackedAlive = !childHasExited(starts.get(vm.id)) && startedMeta.get(vm.id)?.configPath === configPath
  const explicitToken = String(token || '').trim()
  const resolvedIdentity =
    codexIdentity || computerProfile ? resolveCodexIdentity(projectRoot, vm, { codexIdentity, computerProfile }) : null

  if (cached && (trackedAlive || fs.existsSync(configPath))) {
    const secret = explicitToken || cached.secret
    const deviceId = resolvedIdentity?.deviceId || cached.deviceId
    const limitBytes = maxRequestBytes(routing)
    const config = {
      vm_id: vm.id,
      device_id: deviceId,
      socket_path: socketPath,
      credential_path: credentialPath,
      proxy_url: proxy,
      proxy_required: required,
      internal_token: secret,
      max_request_bytes: limitBytes,
      ...codexKernelRequestOptions(routing, vm, { codexIdentity: resolvedIdentity }),
      test_endpoints: process.env.KIN_CODEX_TEST_ENDPOINTS === '1',
    }
    const nextConfigText = `${JSON.stringify(config, null, 2)}\n`
    latestSlotConfigMeta.set(vm.id, {
      projectRoot,
      vm,
      proxyUrl: proxy,
      proxyRequired: required,
      routing,
      credentialPath,
      maxRequestBytes: limitBytes,
      maxConcurrency,
      codexIdentity: resolvedIdentity,
      deviceId,
    })
    if (cached.configText === nextConfigText && cached.secret === secret) {
      supervisorStats.configCacheHits += 1
      return { runDir, socketPath, configPath, credentialPath, tokenPath, installationId: deviceId }
    }
    fs.mkdirSync(runDir, { recursive: true, mode: 0o700 })
    if (path.dirname(socketPath) !== runDir) {
      fs.mkdirSync(path.dirname(socketPath), { recursive: true, mode: 0o700 })
    }
    if (cached.secret !== secret) {
      fs.writeFileSync(tokenPath, `${secret}\n`, { mode: 0o600 })
    }
    if (deviceId !== cached.deviceId) {
      fs.writeFileSync(installationPath, `${deviceId}\n`, { mode: 0o600 })
    }
    fs.writeFileSync(configPath, nextConfigText, { mode: 0o600 })
    configWriteCache.set(configPath, { secret, deviceId, configText: nextConfigText, maxRequestBytes: limitBytes })
    supervisorStats.configWrites += 1
    invalidateCodexKernelHealthCache(vm.id)
    return { runDir, socketPath, configPath, credentialPath, tokenPath, installationId: deviceId }
  }

  fs.mkdirSync(runDir, { recursive: true, mode: 0o700 })
  if (path.dirname(socketPath) !== runDir) {
    fs.mkdirSync(path.dirname(socketPath), { recursive: true, mode: 0o700 })
  }
  let secret = explicitToken
  if (!secret) {
    try {
      secret = fs.readFileSync(tokenPath, 'utf8').trim()
    } catch {}
  }
  if (!secret) secret = crypto.randomBytes(24).toString('hex')
  fs.writeFileSync(tokenPath, `${secret}\n`, { mode: 0o600 })
  let deviceId = resolvedIdentity?.deviceId || ''
  if (!deviceId) {
    try {
      deviceId = fs.readFileSync(installationPath, 'utf8').trim()
    } catch (error) {
      if (error.code !== 'ENOENT') throw error
    }
  }
  // Official installation identity is a random UUID, never a VM or hardware fingerprint.
  if (!UUID_V4_RE.test(deviceId) && !UUID_ANY_RE.test(deviceId)) {
    deviceId = crypto.randomUUID()
  }
  fs.writeFileSync(installationPath, `${deviceId}\n`, { mode: 0o600 })
  const limitBytes = maxRequestBytes(routing)
  const config = {
    vm_id: vm.id,
    device_id: deviceId,
    socket_path: socketPath,
    credential_path: credentialPath,
    proxy_url: proxy,
    proxy_required: required,
    internal_token: secret,
    max_request_bytes: limitBytes,
    ...codexKernelRequestOptions(routing, vm, { codexIdentity: resolvedIdentity }),
    test_endpoints: process.env.KIN_CODEX_TEST_ENDPOINTS === '1',
  }
  const configText = `${JSON.stringify(config, null, 2)}\n`
  fs.writeFileSync(configPath, configText, { mode: 0o600 })
  configWriteCache.set(configPath, { secret, deviceId, configText, maxRequestBytes: limitBytes })
  latestSlotConfigMeta.set(vm.id, {
    projectRoot,
    vm,
    proxyUrl: proxy,
    proxyRequired: required,
    routing,
    credentialPath,
    maxRequestBytes: limitBytes,
    maxConcurrency,
    codexIdentity: resolvedIdentity,
    deviceId,
  })
  supervisorStats.configWrites += 1
  return { runDir, socketPath, configPath, credentialPath, tokenPath, installationId: deviceId }
}

export function codexKernelBinDigest(bin) {
  if (!bin) return ''
  try {
    const st = fs.statSync(bin)
    const key = `${st.size}\0${st.mtimeMs}\0${st.ino}`
    const cached = binDigestCache.get(bin)
    if (cached?.key === key) return cached.digest
    const digest = crypto.createHash('sha256').update(fs.readFileSync(bin)).digest('hex')
    binDigestCache.set(bin, { key, digest })
    return digest
  } catch {
    return ''
  }
}

export function shouldRecycleCodexKernel({
  wanted = 0,
  stamped = 0,
  inFlight = 0,
  binDigest = '',
  stampedBinDigest = '',
} = {}) {
  if (!(inFlight <= 1)) return false
  const limitChanged = wanted > 0 && stamped > 0 && wanted !== stamped
  const binChanged = Boolean(binDigest && stampedBinDigest && binDigest !== stampedBinDigest)
  return limitChanged || binChanged
}

function limitStampPath(configPath) {
  return configPath ? path.join(path.dirname(configPath), 'codex-kernel.limit') : ''
}

function binStampPath(configPath) {
  return configPath ? path.join(path.dirname(configPath), 'codex-kernel.bin') : ''
}

function readLimitStamp(configPath) {
  try {
    return Number(fs.readFileSync(limitStampPath(configPath), 'utf8')) || 0
  } catch {
    return 0
  }
}

function writeLimitStamp(configPath, bytes) {
  if (!configPath || !(bytes > 0)) return
  fs.writeFileSync(limitStampPath(configPath), `${bytes}\n`, { mode: 0o600 })
}

function readBinStamp(configPath) {
  try {
    return fs.readFileSync(binStampPath(configPath), 'utf8').trim()
  } catch {
    return ''
  }
}

function writeBinStamp(configPath, digest) {
  if (!configPath || !digest) return
  if (!fs.existsSync(path.dirname(configPath))) return
  fs.writeFileSync(binStampPath(configPath), `${digest}\n`, { mode: 0o600 })
}

function readStampFile(filePath) {
  try {
    return fs.readFileSync(filePath, 'utf8').trim()
  } catch {
    return ''
  }
}

function writeStampFile(filePath, value) {
  if (!filePath || !value) return
  if (!fs.existsSync(path.dirname(filePath))) return
  fs.writeFileSync(filePath, `${value}\n`, { mode: 0o600 })
}

function configRequestBytes(configPath) {
  try {
    return Number(JSON.parse(fs.readFileSync(configPath, 'utf8')).max_request_bytes) || 0
  } catch {
    return 0
  }
}

function childHasExited(child) {
  return !child || child.exitCode != null || child.signalCode != null
}

function waitForChildExit(child, timeoutMs) {
  if (childHasExited(child)) return Promise.resolve(true)
  if (!(timeoutMs > 0)) return Promise.resolve(false)
  return new Promise((resolve) => {
    let settled = false
    const finish = (exited) => {
      if (settled) return
      settled = true
      clearTimeout(timer)
      resolve(exited)
    }
    const timer = setTimeout(() => finish(childHasExited(child)), timeoutMs)
    child.once('exit', () => finish(true))
  })
}

/** SIGTERM, then SIGKILL. Unlink the socket only after the process is actually gone. */
export async function finishCodexRecycle(child, socketPath, { termMs = 2000, killMs = 1000 } = {}) {
  if (!childHasExited(child)) {
    try {
      child.kill('SIGTERM')
    } catch {}
  }
  let exited = await waitForChildExit(child, termMs)
  if (!exited && killMs > 0) {
    try {
      child.kill('SIGKILL')
    } catch {}
    exited = await waitForChildExit(child, killMs)
  }
  if (!exited) return { exited: false }
  if (socketPath) {
    try {
      fs.unlinkSync(socketPath)
    } catch {}
    clearCodexKernelSocketCache(socketPath)
  }
  return { exited: true }
}

// A detached process survives its controller. Verify actual socket ownership instead
// of trusting persisted PIDs (which may already belong to an unrelated process).
async function stopDetachedKernel(paths, { termMs = 2000, killMs = 1000 } = {}) {
  let original
  try {
    original = fs.statSync(paths.socketPath)
  } catch {
    return { ok: false, reason: 'untracked_kernel' }
  }
  try {
    const { stdout } = await runFile(
      'python3',
      [ownerHelper, paths.socketPath, paths.configPath, String(termMs), String(killMs)],
      {
        timeout: termMs + killMs + 5000,
      },
    )
    const result = JSON.parse(stdout)
    if (!result.ok)
      return { ...result, reason: result.reason === 'recycle_timeout' ? result.reason : 'untracked_kernel' }
    try {
      const current = fs.statSync(paths.socketPath)
      if (current.dev === original.dev && current.ino === original.ino) fs.unlinkSync(paths.socketPath)
    } catch {}
    clearCodexKernelSocketCache(paths.socketPath)
    return { ok: true, stopped: true }
  } catch {
    return { ok: false, reason: 'untracked_kernel' }
  }
}

/** Stop a single-account ABI 1 per-slot process and wait for exit. */
export function stopPerSlotCodexKernel(exec, opts = {}) {
  const vmId = exec?.vmId || exec?.vm?.id || (typeof exec === 'string' ? exec : '')
  if (!vmId) return Promise.resolve({ ok: true, stopped: false })
  if (stops.has(vmId)) return stops.get(vmId)
  invalidateCodexKernelHealthCache(vmId)
  const pending = (async () => {
    const child = starts.get(vmId)
    const paths = typeof exec === 'object' ? codexKernelPaths(exec) : { socketPath: null, configPath: null }
    if (!child) {
      if (!paths.socketPath || !fs.existsSync(paths.socketPath)) return { ok: true, stopped: false }
      let original = null
      try {
        original = fs.statSync(paths.socketPath)
      } catch {
        original = null
      }
      const health = await codexKernelHealth(exec, { timeoutMs: 500 })
      if (['ENOENT', 'ECONNREFUSED', 'ENOTSOCK'].includes(health.code)) {
        // Stale socket file with no listener: remove it so hasResidualPerSlotKernel
        // stops reporting a residual kernel that does not exist. CAS-guarded like
        // stopDetachedKernel: never unlink a file a spawning kernel re-created.
        try {
          if (original) {
            const current = fs.statSync(paths.socketPath)
            if (current.dev === original.dev && current.ino === original.ino) fs.unlinkSync(paths.socketPath)
          }
        } catch {}
        clearCodexKernelSocketCache(paths.socketPath)
        return { ok: true, stopped: false, cleanedStaleSocket: true }
      }
      // Verify the detached owner; do not interrupt the draining controller.
      if (isOverlap() || handoverRole() !== 'leader') return { ok: false, reason: 'controller_overlap' }
      return stopDetachedKernel(paths, opts)
    }
    const gone = await finishCodexRecycle(child, paths.socketPath, opts)
    if (!gone.exited) return { ok: false, reason: 'recycle_timeout' }
    if (starts.get(vmId) === child) {
      starts.delete(vmId)
      startedMeta.delete(vmId)
    }
    return { ok: true, stopped: true }
  })()
  const settled = pending.finally(() => {
    if (stops.get(vmId) === settled) stops.delete(vmId)
  })
  stops.set(vmId, settled)
  return settled
}

/** Explicit reload must stop the host process (and unregister from shared ABI 2 if present). */
export async function stopCodexKernelAndWait(exec, opts = {}) {
  const vmId = exec?.vmId || exec?.vm?.id || (typeof exec === 'string' ? exec : '')
  if (vmId && sharedAccountState.has(vmId)) {
    await removeSharedCodexAccount(vmId, { ...opts, force: opts.force !== false }).catch(() => {})
  }
  return stopPerSlotCodexKernel(exec, opts)
}

function writeSharedKernelConfig(paths, opts = {}) {
  fs.mkdirSync(paths.runDir, { recursive: true, mode: 0o700 })
  let secret = String(opts.token || '').trim()
  if (!secret) {
    try {
      secret = fs.readFileSync(paths.tokenPath, 'utf8').trim()
    } catch {}
  }
  if (!secret) {
    try {
      const existingCfg = JSON.parse(fs.readFileSync(paths.configPath, 'utf8'))
      if (typeof existingCfg?.internal_token === 'string' && existingCfg.internal_token.trim()) {
        secret = existingCfg.internal_token.trim()
      }
    } catch {}
  }
  if (!secret) secret = crypto.randomBytes(24).toString('hex')
  fs.writeFileSync(paths.tokenPath, `${secret}\n`, { mode: 0o600 })
  const testEndpoints = opts.testEndpoints === true || process.env.KIN_CODEX_TEST_ENDPOINTS === '1'
  const config = {
    socket_path: paths.socketPath,
    internal_token: secret,
    max_accounts: Number(opts.maxAccounts) > 0 ? Math.floor(Number(opts.maxAccounts)) : DEFAULT_MAX_ACCOUNTS,
    breaker_cooldown_ms:
      Number(opts.breakerCooldownMs) > 0 ? Math.floor(Number(opts.breakerCooldownMs)) : DEFAULT_BREAKER_COOLDOWN_MS,
    ...(opts.wsLimits && typeof opts.wsLimits === 'object' ? { ws_limits: opts.wsLimits } : {}),
    ...(opts.ingressLimits && typeof opts.ingressLimits === 'object' ? { ingress_limits: opts.ingressLimits } : {}),
    test_endpoints: testEndpoints,
    ...(testEndpoints && opts.chatgptBaseUrl ? { chatgpt_base_url: opts.chatgptBaseUrl } : {}),
    ...(testEndpoints && opts.oauthTokenUrl ? { oauth_token_url: opts.oauthTokenUrl } : {}),
    ...(testEndpoints && opts.openaiApiBaseUrl ? { openai_api_base_url: opts.openaiApiBaseUrl } : {}),
  }
  const configText = `${JSON.stringify(config, null, 2)}\n`
  let existingText = ''
  try {
    existingText = fs.readFileSync(paths.configPath, 'utf8')
  } catch {}
  if (existingText !== configText) {
    fs.writeFileSync(paths.configPath, configText, { mode: 0o600 })
  }
  return { secret, config }
}

async function waitForSharedHealth(target, child, timeoutMs) {
  const deadline = Date.now() + Math.max(200, Number(timeoutMs) || 8000)
  let last = { ok: false, reason: 'not_ready' }
  while (Date.now() < deadline) {
    if (child && childHasExited(child)) {
      return {
        ok: false,
        reason: 'exited_early',
        exitCode: child.exitCode,
        signalCode: child.signalCode,
        health: last,
      }
    }
    last = await healthCodexKernel(target, { timeoutMs: 500 }).catch((error) => ({
      ok: false,
      reason: 'health_error',
      error: String(error.message || error),
    }))
    if (last?.ok || Number(last?.status) === 200) return { ok: true, health: last }
    await new Promise((r) => setTimeout(r, 50))
  }
  return { ok: false, reason: 'health_timeout', health: last }
}

function clearSharedAccountsForSocket(socketPath) {
  for (const [ref, entry] of [...sharedAccountState.entries()]) {
    if (entry.socketPath === socketPath) {
      sharedAccountState.delete(ref)
      invalidateCodexKernelHealthCache(ref)
    }
  }
}

export function stopSharedCodexKernel(opts = {}) {
  const paths =
    opts.vmsDir || opts.projectRoot || opts.configPath || opts.socketPath
      ? sharedCodexKernelPaths(opts)
      : activeSharedKey && sharedDaemons.has(activeSharedKey)
        ? sharedDaemons.get(activeSharedKey).paths
        : sharedCodexKernelPaths(opts)
  const key = paths.configPath
  if (sharedStopping.has(key)) return sharedStopping.get(key)
  const pending = (async () => {
    const state = sharedDaemons.get(key)
    const child = state?.child || null
    clearSharedAccountsForSocket(paths.socketPath)
    if (!child || childHasExited(child)) {
      if (state) {
        state.child = null
        state.cachedHealth = null
        state.cachedHealthAt = 0
      }
      if (!fs.existsSync(paths.socketPath)) return { ok: true, stopped: false }
      let token = state?.token || ''
      if (!token) {
        try {
          token = fs.readFileSync(paths.tokenPath, 'utf8').trim()
        } catch {}
      }
      const health = await healthCodexKernel({ socketPath: paths.socketPath, token }, { timeoutMs: 500 })
      if (health.code === 'ENOENT' || health.code === 'ECONNREFUSED') return { ok: true, stopped: false }
      if (isOverlap() || handoverRole() !== 'leader') return { ok: false, reason: 'controller_overlap' }
      const stopped = await stopDetachedKernel(paths, opts)
      if (stopped.ok) {
        sharedDaemons.delete(key)
        if (activeSharedKey === key) activeSharedKey = null
      }
      return stopped
    }
    const gone = await finishCodexRecycle(child, paths.socketPath, opts)
    if (!gone.exited) return { ok: false, reason: 'recycle_timeout' }
    sharedDaemons.delete(key)
    if (activeSharedKey === key) activeSharedKey = null
    return { ok: true, stopped: true }
  })()
  const settled = pending.finally(() => {
    if (sharedStopping.get(key) === settled) sharedStopping.delete(key)
  })
  sharedStopping.set(key, settled)
  return settled
}

export function ensureSharedCodexKernel(opts = {}) {
  const paths = sharedCodexKernelPaths(opts)
  const key = paths.configPath
  const previous = sharedEnsuring.get(key)
  const run = previous
    ? previous.catch(() => {}).then(() => ensureSharedCodexKernelOnce(paths, opts))
    : ensureSharedCodexKernelOnce(paths, opts)
  const pending = run.finally(() => {
    if (sharedEnsuring.get(key) === pending) sharedEnsuring.delete(key)
  })
  sharedEnsuring.set(key, pending)
  return pending
}

async function ensureSharedCodexKernelOnce(
  paths,
  {
    timeoutMs = 8000,
    requestLease,
    requestVmId,
    healthCacheTtlMs = DEFAULT_HEALTH_CACHE_TTL_MS,
    forceHealthCheck = false,
    token,
    maxAccounts,
    breakerCooldownMs,
    wsLimits,
    ingressLimits,
    testEndpoints,
    chatgptBaseUrl,
    oauthTokenUrl,
    openaiApiBaseUrl,
  } = {},
) {
  const key = paths.configPath
  const stopping = sharedStopping.get(key)
  if (stopping) {
    const stopped = await stopping
    if (!stopped.ok) return stopped
  }
  const bin = codexKernelBinPath()
  if (!bin) return { ok: false, reason: 'bin_missing' }
  const binDigest = codexKernelBinDigest(bin)
  const cachedCap = binDigest ? binSharedCapabilityCache.get(binDigest) : null
  if (cachedCap && cachedCap.supported === false) {
    return {
      ok: false,
      reason: 'abi2_unsupported',
      fallbackToPerSlot: true,
      detail: cachedCap.reason || 'binary does not support ABI 2 shared mode',
    }
  }

  let state = sharedDaemons.get(key) || null
  const trackedAlive = Boolean(state?.child && !childHasExited(state.child))
  const stampedBinDigest = (trackedAlive && state?.binDigest) || readStampFile(paths.binStampPath)
  const binChanged = Boolean(binDigest && stampedBinDigest && binDigest !== stampedBinDigest)
  const ownSeat = ownsCodexKernelInFlight(requestVmId, requestLease) ? 1 : 0
  if (binChanged && getTotalCodexKernelInFlight() <= ownSeat && !isOverlap() && handoverRole() === 'leader') {
    const stopped = await stopSharedCodexKernel({
      vmsDir: paths.vmsDir,
      configPath: paths.configPath,
      socketPath: paths.socketPath,
      tokenPath: paths.tokenPath,
    })
    if (!stopped.ok) return stopped
    state = null
  }

  if (
    state &&
    trackedAlive &&
    !forceHealthCheck &&
    healthCacheTtlMs > 0 &&
    state.cachedHealth &&
    Date.now() - state.cachedHealthAt < healthCacheTtlMs
  ) {
    activeSharedKey = key
    return {
      ok: true,
      mode: 'shared',
      reused: true,
      cachedHealth: true,
      socketPath: paths.socketPath,
      tokenPath: paths.tokenPath,
      token: state.token,
      configPath: paths.configPath,
      vmsDir: paths.vmsDir,
      health: state.cachedHealth,
      describe: state.describe,
    }
  }

  const { secret } = writeSharedKernelConfig(paths, {
    token,
    maxAccounts,
    breakerCooldownMs,
    wsLimits,
    ingressLimits,
    testEndpoints,
    chatgptBaseUrl,
    oauthTokenUrl,
    openaiApiBaseUrl,
  })
  const target = { mode: 'shared', socketPath: paths.socketPath, tokenPath: paths.tokenPath, token: secret }

  // Check whether a live shared daemon already owns this socket (reuse / detached adopt).
  const existing = await healthCodexKernel(target, { timeoutMs: 500 }).catch(() => ({
    ok: false,
    code: 'ENOENT',
  }))
  if (existing?.ok && Number(existing.status) === 200) {
    const described = await describeCodexKernel(target, { timeoutMs: 2000 })
    if (!kernelSupportsSharedAbi2(described)) {
      if (binDigest) {
        binSharedCapabilityCache.set(binDigest, {
          supported: false,
          abi: Number(described?.abi || 0),
          capabilities: described?.capabilities || [],
          reason: 'describe_missing_abi2_multi_account',
          at: Date.now(),
        })
      }
      console.warn(
        `[codex-kernel] shared daemon on ${paths.socketPath} does not advertise ABI 2 multi_account (abi=${described?.abi ?? 'unknown'}); falling back to per-slot ABI 1`,
      )
      return { ok: false, reason: 'abi2_unsupported', fallbackToPerSlot: true, describe: described }
    }
    if (binDigest) {
      binSharedCapabilityCache.set(binDigest, {
        supported: true,
        abi: Number(described.abi),
        capabilities: Array.isArray(described.capabilities) ? [...described.capabilities] : [],
        at: Date.now(),
      })
    }
    const nextState = {
      child: trackedAlive ? state.child : null,
      paths,
      token: secret,
      binDigest: stampedBinDigest || binDigest,
      describe: described,
      cachedHealth: existing,
      cachedHealthAt: Date.now(),
    }
    sharedDaemons.set(key, nextState)
    activeSharedKey = key
    return {
      ok: true,
      mode: 'shared',
      reused: true,
      socketPath: paths.socketPath,
      tokenPath: paths.tokenPath,
      token: secret,
      configPath: paths.configPath,
      vmsDir: paths.vmsDir,
      health: existing,
      describe: described,
    }
  }

  // If a non-ENOENT/ECONNREFUSED error happened on an existing socket, do not unlink a live listener.
  if (existing?.code && !['ENOENT', 'ECONNREFUSED'].includes(existing.code)) {
    return { ok: false, reason: 'health_timeout', health: existing }
  }

  clearCodexKernelSocketCache(paths.socketPath)
  clearSharedAccountsForSocket(paths.socketPath)

  const child = spawn(bin, ['--shared', paths.configPath], {
    env: kernelEnv(),
    stdio: 'ignore',
    detached: true,
  })
  child.unref()
  child.once('exit', () => {
    const current = sharedDaemons.get(key)
    if (current?.child === child) {
      current.child = null
      current.cachedHealth = null
      current.cachedHealthAt = 0
      clearSharedAccountsForSocket(paths.socketPath)
    }
  })

  const ready = await waitForSharedHealth(target, child, timeoutMs)
  if (!ready.ok) {
    if (!childHasExited(child)) {
      await finishCodexRecycle(child, paths.socketPath, { termMs: 1000, killMs: 500 })
    }
    if (ready.reason === 'exited_early') {
      if (binDigest) {
        binSharedCapabilityCache.set(binDigest, {
          supported: false,
          abi: 1,
          capabilities: [],
          reason: `shared_exited_early_${ready.exitCode ?? ready.signalCode ?? 'unknown'}`,
          at: Date.now(),
        })
      }
      console.warn(
        `[codex-kernel] binary ${bin} exited early under --shared (code=${ready.exitCode ?? ready.signalCode}); falling back to per-slot ABI 1`,
      )
      return { ok: false, reason: 'abi2_unsupported', fallbackToPerSlot: true, detail: ready.reason }
    }
    return { ok: false, reason: ready.reason || 'health_timeout', health: ready.health }
  }

  const described = await describeCodexKernel(target, { timeoutMs: 2000 })
  if (!kernelSupportsSharedAbi2(described)) {
    await finishCodexRecycle(child, paths.socketPath, { termMs: 1000, killMs: 500 })
    if (binDigest) {
      binSharedCapabilityCache.set(binDigest, {
        supported: false,
        abi: Number(described?.abi || 0),
        capabilities: described?.capabilities || [],
        reason: 'describe_missing_abi2_multi_account',
        at: Date.now(),
      })
    }
    console.warn(
      `[codex-kernel] binary ${bin} does not support ABI 2 multi_account (abi=${described?.abi ?? 'unknown'}); falling back to per-slot ABI 1`,
    )
    return { ok: false, reason: 'abi2_unsupported', fallbackToPerSlot: true, describe: described }
  }

  if (binDigest) {
    binSharedCapabilityCache.set(binDigest, {
      supported: true,
      abi: Number(described.abi),
      capabilities: Array.isArray(described.capabilities) ? [...described.capabilities] : [],
      at: Date.now(),
    })
  }
  writeStampFile(paths.binStampPath, binDigest)
  const nextState = {
    child,
    paths,
    token: secret,
    binDigest,
    describe: described,
    cachedHealth: ready.health,
    cachedHealthAt: Date.now(),
  }
  sharedDaemons.set(key, nextState)
  activeSharedKey = key
  return {
    ok: true,
    mode: 'shared',
    reused: false,
    socketPath: paths.socketPath,
    tokenPath: paths.tokenPath,
    token: secret,
    configPath: paths.configPath,
    vmsDir: paths.vmsDir,
    health: ready.health,
    describe: described,
  }
}

export function getSharedCodexKernelInfo(opts = {}) {
  const key =
    opts.vmsDir || opts.projectRoot || opts.configPath || opts.socketPath
      ? sharedCodexKernelPaths(opts).configPath
      : activeSharedKey
  const state = key ? sharedDaemons.get(key) || null : null
  const socketPath = state?.paths?.socketPath || null
  const accountGenerations = {}
  for (const [ref, entry] of sharedAccountState.entries()) {
    if (!socketPath || entry.socketPath === socketPath) {
      accountGenerations[ref] = entry.envGeneration
    }
  }
  return {
    mode: getCodexKernelMode(),
    running: Boolean(state && (state.child ? !childHasExited(state.child) : state.cachedHealth?.ok)),
    pid: state?.child && !childHasExited(state.child) ? state.child.pid : null,
    socketPath,
    tokenPath: state?.paths?.tokenPath || null,
    configPath: state?.paths?.configPath || null,
    vmsDir: state?.paths?.vmsDir || null,
    abi: state?.describe?.abi ?? null,
    capabilities: Array.isArray(state?.describe?.capabilities) ? [...state.describe.capabilities] : [],
    registryState: state?.cachedHealth?.registry_state || null,
    binDigest: state?.binDigest || null,
    accountsCount: Object.keys(accountGenerations).length,
    accountGenerations,
  }
}

export function resolveSharedCodexKernelTarget({
  projectRoot,
  getMode = getCodexKernelMode,
  getInfo = getSharedCodexKernelInfo,
} = {}) {
  const mode = getMode()
  const sharedInfo = getInfo({ projectRoot })
  if (mode !== 'shared') return { mode, sharedInfo, target: null }
  const sharedPaths = sharedCodexKernelPaths({ projectRoot })
  const socketPath = sharedInfo?.socketPath || (fs.existsSync(sharedPaths.socketPath) ? sharedPaths.socketPath : null)
  if (!socketPath) return { mode, sharedInfo, target: null }
  return {
    mode,
    sharedInfo,
    target: {
      mode: 'shared',
      socketPath,
      tokenPath: sharedInfo?.tokenPath || sharedPaths.tokenPath,
    },
  }
}

export function getSharedCodexAccountGen(vmId) {
  const ref = String(vmId || '').trim()
  if (!ref) return null
  return sharedAccountState.get(ref)?.envGeneration ?? null
}

function sameAccountEnvContent(a, b) {
  if (!a || !b) return false
  return (
    a.ref === b.ref &&
    a.enabled === b.enabled &&
    a.credential_path === b.credential_path &&
    a.device_id === b.device_id &&
    a.proxy_url === b.proxy_url &&
    a.proxy_required === b.proxy_required &&
    a.max_request_bytes === b.max_request_bytes &&
    a.max_concurrency === b.max_concurrency &&
    JSON.stringify(a.telemetry_runtime || null) === JSON.stringify(b.telemetry_runtime || null)
  )
}

function syncSlotConfigMetaFromShared(ref, accountEnv, identity, routing) {
  if (!ref || !accountEnv) return
  latestSlotConfigMeta.set(ref, {
    routing: routing ?? latestSlotConfigMeta.get(ref)?.routing,
    proxyUrl: accountEnv.proxy_url,
    proxyRequired: accountEnv.proxy_required,
    credentialPath: accountEnv.credential_path,
    maxConcurrency: accountEnv.max_concurrency,
    codexIdentity: identity || null,
  })
}

function buildSharedAccountEnv(projectRoot, vm, opts = {}, baseGeneration = 1, expectedGeneration = 0) {
  const ref = String(vm?.id || '').trim()
  const cachedMeta = latestSlotConfigMeta.get(ref) || null
  const routing = opts.routing ?? cachedMeta?.routing
  // Never let stale cachedMeta.codexIdentity shadow a freshly-written computer-profile.json on disk.
  // Only honor an explicit caller-provided opts.codexIdentity; otherwise resolve fresh from disk/vm.
  const identity = resolveCodexIdentity(projectRoot, vm, {
    codexIdentity: opts.codexIdentity,
    computerProfile: opts.computerProfile,
  })
  const hasExplicitProxy = opts.proxyUrl !== undefined || opts.proxyRequired !== undefined
  const vmHasProxyInfo = Boolean(vm && typeof vm === 'object' && ('proxy' in vm || vm.runtime?.worker_proxy != null))
  const proxyResolved = hasExplicitProxy
    ? resolveSlotProxy(vm, { proxyUrl: opts.proxyUrl, proxyRequired: opts.proxyRequired })
    : vmHasProxyInfo
      ? resolveSlotProxy(vm, { proxyRequired: opts.proxyRequired ?? true })
      : cachedMeta
        ? { proxy: cachedMeta.proxyUrl, required: cachedMeta.proxyRequired }
        : resolveSlotProxy(vm, { proxyRequired: opts.proxyRequired ?? true })
  const credentialPath =
    opts.credentialPath || cachedMeta?.credentialPath || path.join(projectRoot, 'vms', ref, 'codex-credentials.json')
  const limitBytes = Number(opts.maxRequestBytes) || maxRequestBytes(routing)
  const maxConcurrency =
    Number(opts.maxConcurrency || cachedMeta?.maxConcurrency || vm?.max_concurrency || vm?.codex?.max_concurrency) ||
    DEFAULT_ACCOUNT_CONCURRENCY
  const accountEnv = {
    ref,
    env_generation: baseGeneration,
    expected_env_generation: expectedGeneration,
    enabled: opts.enabled ?? vm?.enabled !== false,
    credential_path: credentialPath,
    device_id: identity.deviceId,
    ...(identity.telemetryRuntime ? { telemetry_runtime: identity.telemetryRuntime } : {}),
    proxy_url: proxyResolved.proxy,
    proxy_required: proxyResolved.required,
    max_request_bytes: limitBytes,
    max_concurrency: Math.max(1, Math.floor(maxConcurrency)),
  }
  return { accountEnv, identity }
}

function hasResidualPerSlotKernel(projectRoot, vmId) {
  if (starts.has(vmId) && !childHasExited(starts.get(vmId))) return true
  if (!projectRoot || !vmId) return false
  const sockPath = path.join(projectRoot, 'vms', vmId, 'run', 'codex-kernel.sock')
  return fs.existsSync(sockPath)
}

async function ensurePerSlotStoppedBeforeShared(projectRoot, vm, opts = {}) {
  const vmId = String(vm?.id || '').trim()
  if (!vmId || !hasResidualPerSlotKernel(projectRoot, vmId)) return { ok: true, stopped: false }
  const perSlotExec = {
    vmId,
    homeDir: path.join(projectRoot, 'vms', vmId, 'cli-home'),
    vm: vm || { id: vmId },
  }
  // Untracked slot whose residual socket has no listener: the file is inert garbage
  // left by a crashed or recycled ABI 1 kernel. The in-flight gate below exists to
  // drain a LIVE per-slot kernel; gating on traffic here only re-arms per_slot_busy
  // on every reconcile while the slot serves normally through the shared kernel.
  if (!starts.has(vmId) && (await isStalePerSlotSocket(perSlotExec))) {
    return { ok: true, stopped: false, cleanedStaleSocket: true }
  }
  const inFlight = effectiveCodexInFlight(vmId)
  const ownSeat = ownsCodexKernelInFlight(vmId, opts.requestLease) ? 1 : 0
  if (inFlight > ownSeat) {
    return { ok: false, reason: 'per_slot_busy' }
  }
  if (!starts.has(vmId) && (isOverlap() || handoverRole() !== 'leader')) {
    return { ok: false, reason: 'controller_overlap' }
  }
  return stopPerSlotCodexKernel(perSlotExec, opts)
}

/**
 * True when the slot has an untracked codex-kernel.sock with no live listener.
 * Such a file is removed on detection: a kernel re-spawn re-creates it on bind,
 * so unlinking cannot race a starting kernel, while leaving it in place makes
 * `hasResidualPerSlotKernel` report a kernel that does not exist.
 */
async function isStalePerSlotSocket(exec) {
  const paths = codexKernelPaths(exec)
  if (!paths.socketPath || !fs.existsSync(paths.socketPath)) return false
  let original = null
  try {
    original = fs.statSync(paths.socketPath)
  } catch {
    return false
  }
  const health = await codexKernelHealth(exec, { timeoutMs: 500 }).catch(() => null)
  if (!['ENOENT', 'ECONNREFUSED', 'ENOTSOCK'].includes(health?.code)) return false
  try {
    // CAS-guard the unlink: a kernel (re)spawn between probe and unlink replaces
    // the file with a fresh inode — never remove that one.
    const current = fs.statSync(paths.socketPath)
    if (current.dev === original.dev && current.ino === original.ino) fs.unlinkSync(paths.socketPath)
  } catch {}
  clearCodexKernelSocketCache(paths.socketPath)
  invalidateCodexKernelHealthCache(exec?.vmId)
  return true
}

const HARD_DOWN_CODEX_STATUSES = new Set(['stopped', 'dead', 'error', 'disabled'])

export async function reconcileSharedCodexAccounts(vms = [], opts = {}) {
  const activeVms = (Array.isArray(vms) ? vms : []).filter(
    (vm) => vm?.id && !HARD_DOWN_CODEX_STATUSES.has(String(vm.status || '').toLowerCase()),
  )
  const projectRoot = resolveProjectRootFromExecOrOpts(null, opts)
  const vmsDir = resolveVmsDir(opts)
  const shared = await ensureSharedCodexKernel({ ...opts, vmsDir })
  if (!shared.ok) return shared
  const target = {
    mode: 'shared',
    socketPath: shared.socketPath,
    tokenPath: shared.tokenPath,
    token: shared.token,
  }

  let listed = await listSharedCodexAccounts(target, { timeoutMs: opts.timeoutMs ?? 5000 })
  const liveRefs = new Set(
    (listed.ok ? listed.accounts : []).map((row) => String(row?.ref || '').trim()).filter(Boolean),
  )

  // Single-writer red line: stop any residual ABI 1 per-slot processes before
  // registering accounts. A slot that cannot be drained right now (live per-slot
  // kernel serving traffic, or an overlapping controller owns the stop) is SKIPPED
  // instead of aborting the whole reconcile: an aborted boot reconcile leaves every
  // account unregistered and 404ing `account_unknown` until an operator re-runs it.
  // Reconcile replaces the registry with the submitted set, so a busy slot whose
  // account is ALREADY registered stays in the payload — dropping it would evict a
  // live account; an unregistered one is simply left for on-demand upsert.
  const skipped = []
  const registeredVms = []
  for (const vm of activeVms) {
    const stopped = await ensurePerSlotStoppedBeforeShared(projectRoot, vm, opts)
    if (stopped.ok) {
      registeredVms.push(vm)
    } else if (liveRefs.has(String(vm.id).trim())) {
      registeredVms.push(vm)
    } else {
      skipped.push({ ref: String(vm.id).trim(), reason: stopped.reason })
    }
  }
  if (registeredVms.length === 0 && activeVms.length > 0) {
    return { ok: false, reason: 'all_slots_busy', skipped, socketPath: shared.socketPath }
  }

  const buildListWithKernelGens = (listedAccounts = []) => {
    const kernelGens = new Map()
    for (const row of listedAccounts) {
      if (row?.ref && Number(row.env_generation) >= 1) {
        kernelGens.set(row.ref, Number(row.env_generation))
      }
    }
    const built = []
    for (const vm of registeredVms) {
      const ref = String(vm.id).trim()
      const cached = sharedAccountState.get(ref)
      const kernelGen = kernelGens.get(ref) || 0
      const baseGen = Math.max(cached?.envGeneration || 0, kernelGen)
      const probe = buildSharedAccountEnv(projectRoot, vm, opts, Math.max(1, baseGen), baseGen)
      const unchanged =
        cached && cached.socketPath === shared.socketPath && sameAccountEnvContent(cached.accountEnv, probe.accountEnv)
      const nextGen = unchanged && baseGen >= 1 ? baseGen : baseGen + 1
      const { accountEnv, identity } = buildSharedAccountEnv(projectRoot, vm, opts, nextGen, baseGen)
      built.push({ ref, accountEnv, identity })
    }
    return built
  }

  let revision = listed.ok ? listed.registry_revision : undefined
  let built = buildListWithKernelGens(listed.ok ? listed.accounts : [])
  let ack = await reconcileCodexAccounts(
    target,
    {
      accounts: built.map((item) => item.accountEnv),
      ...(revision ? { expected_registry_revision: revision } : {}),
    },
    { timeoutMs: opts.timeoutMs ?? 15_000 },
  )
  // Retry once on conditional reconcile CAS conflict.
  if (!ack.ok && ack.status === 409 && ack.code === 'generation_conflict') {
    listed = await listSharedCodexAccounts(target, { timeoutMs: opts.timeoutMs ?? 5000 })
    revision = listed.ok ? listed.registry_revision : undefined
    built = buildListWithKernelGens(listed.ok ? listed.accounts : [])
    ack = await reconcileCodexAccounts(
      target,
      {
        accounts: built.map((item) => item.accountEnv),
        ...(revision ? { expected_registry_revision: revision } : {}),
      },
      { timeoutMs: opts.timeoutMs ?? 15_000 },
    )
  }
  if (!ack.ok) return ack

  // Refresh local cache to match reconciled set for this shared socket.
  clearSharedAccountsForSocket(shared.socketPath)
  const generations = {}
  for (const item of built) {
    sharedAccountState.set(item.ref, {
      envGeneration: item.accountEnv.env_generation,
      accountEnv: item.accountEnv,
      deviceId: item.identity.deviceId,
      clientEnvironment: item.identity.clientEnvironment,
      telemetryRuntime: item.identity.telemetryRuntime,
      credentialPath: item.accountEnv.credential_path,
      socketPath: shared.socketPath,
    })
    syncSlotConfigMetaFromShared(item.ref, item.accountEnv, item.identity, opts.routing)
    generations[item.ref] = item.accountEnv.env_generation
  }
  const daemonState = sharedDaemons.get(shared.configPath)
  if (daemonState?.cachedHealth) {
    daemonState.cachedHealth = { ...daemonState.cachedHealth, registry_state: ack.registry_state || 'ready' }
  }
  return {
    ok: true,
    mode: 'shared',
    registryState: ack.registry_state || 'ready',
    accounts: ack.accounts ?? built.length,
    skipped,
    socketPath: shared.socketPath,
    tokenPath: shared.tokenPath,
    token: shared.token,
    generations,
  }
}

/** Refs from `expectedRefs` that the shared kernel's live registry is missing. */
export function missingSharedAccountRefs(expectedRefs, listedAccounts) {
  const live = new Set(
    (Array.isArray(listedAccounts) ? listedAccounts : []).map((row) => String(row?.ref || '').trim()).filter(Boolean),
  )
  return (Array.isArray(expectedRefs) ? expectedRefs : [])
    .map((ref) => String(ref || '').trim())
    .filter((ref) => ref && !live.has(ref))
}

/**
 * Reconcile the shared codex kernel and VERIFY the live registry afterwards.
 *
 * The kernel's reconcile ack may report fewer accounts than were submitted
 * (and `reconcileSharedCodexAccounts` returns `ack.accounts ?? built.length`,
 * i.e. the submitted count when the ack omits one), while the serving path
 * 404s with `account_unknown` for any ref the registry actually dropped.
 * Re-read the registry, retry the reconcile while refs are missing, and
 * return the verified counts so boot logs can be trusted.
 */
export async function reconcileSharedCodexAccountsVerified(vms = [], opts = {}) {
  const maxAttempts = Math.max(1, Number(opts.verifyAttempts ?? 3) || 1)
  const retryDelayMs = Math.max(0, Number(opts.verifyRetryDelayMs ?? 1_500) || 0)
  const expectedRefs = (Array.isArray(vms) ? vms : []).map((vm) => String(vm?.id || '').trim()).filter(Boolean)
  let last = null
  for (let attempt = 1; attempt <= maxAttempts; attempt++) {
    last = await reconcileSharedCodexAccounts(vms, opts)
    if (!last?.ok) return { ...last, verified: false, attempt }
    const target = {
      mode: 'shared',
      socketPath: last.socketPath,
      tokenPath: last.tokenPath,
      token: last.token,
    }
    const listed = await listSharedCodexAccounts(target, { timeoutMs: opts.timeoutMs ?? 5_000 }).catch(() => null)
    const missing = missingSharedAccountRefs(expectedRefs, listed?.ok ? listed.accounts : [])
    if (missing.length === 0) {
      return {
        ...last,
        verified: true,
        attempt,
        accounts: (listed?.accounts ?? []).length || last.accounts || expectedRefs.length,
        registryState: listed?.registry_state || last.registryState,
        missing,
      }
    }
    if (attempt >= maxAttempts) {
      return { ...last, verified: false, attempt, missing, accounts: expectedRefs.length - missing.length }
    }
    await new Promise((resolve) => setTimeout(resolve, retryDelayMs * attempt))
  }
  return { ...last, verified: false }
}

export async function upsertSharedCodexAccount(vm, opts = {}) {
  if (!vm?.id) return { ok: false, reason: 'invalid_vm' }
  const ref = String(vm.id).trim()
  const projectRoot = resolveProjectRootFromExecOrOpts(opts.exec || null, opts)
  const vmsDir = resolveVmsDir(opts, opts.exec || null)
  const shared = await ensureSharedCodexKernel({ ...opts, vmsDir, requestVmId: ref })
  if (!shared.ok) return shared

  // Single-writer red line: stop any residual ABI 1 per-slot kernel before registering in ABI 2.
  const stopped = await ensurePerSlotStoppedBeforeShared(projectRoot, vm, opts)
  if (!stopped.ok) return { ok: false, reason: stopped.reason }

  const target = {
    mode: 'shared',
    socketPath: shared.socketPath,
    tokenPath: shared.tokenPath,
    token: shared.token,
  }
  const cached = sharedAccountState.get(ref)
  const sameSocket = cached && cached.socketPath === shared.socketPath
  const prevGen = sameSocket ? cached.envGeneration : 0
  const probe = buildSharedAccountEnv(projectRoot, vm, opts, Math.max(1, prevGen), prevGen)

  // Fast path: already registered on this live shared daemon with identical AccountEnv.
  const daemonState = sharedDaemons.get(shared.configPath)
  const knownReady = (daemonState?.cachedHealth?.registry_state || shared.health?.registry_state) === 'ready'
  if (sameSocket && knownReady && !opts.force && sameAccountEnvContent(cached.accountEnv, probe.accountEnv)) {
    return {
      ok: true,
      mode: 'shared',
      cached: true,
      ref,
      envGeneration: cached.envGeneration,
      socketPath: shared.socketPath,
      tokenPath: shared.tokenPath,
      token: shared.token,
      deviceId: cached.deviceId,
      clientEnvironment: cached.clientEnvironment,
      telemetryRuntime: cached.telemetryRuntime,
      accountEnv: cached.accountEnv,
      health: shared.health,
      describe: shared.describe,
    }
  }

  // ABI 2 requires reconcile before PUT when registry_state is `empty`.
  if (!knownReady) {
    const existingAccounts = []
    for (const [knownRef, entry] of sharedAccountState.entries()) {
      if (entry.socketPath === shared.socketPath && knownRef !== ref) {
        existingAccounts.push(entry.accountEnv)
      }
    }
    const { accountEnv, identity } = buildSharedAccountEnv(projectRoot, vm, opts, Math.max(1, prevGen + 1), 0)
    const ack = await reconcileCodexAccounts(
      target,
      { accounts: [...existingAccounts, accountEnv] },
      { timeoutMs: opts.timeoutMs ?? 10_000 },
    )
    if (!ack.ok) return ack
    sharedAccountState.set(ref, {
      envGeneration: accountEnv.env_generation,
      accountEnv,
      deviceId: identity.deviceId,
      clientEnvironment: identity.clientEnvironment,
      telemetryRuntime: identity.telemetryRuntime,
      credentialPath: accountEnv.credential_path,
      socketPath: shared.socketPath,
    })
    syncSlotConfigMetaFromShared(ref, accountEnv, identity, opts.routing)
    if (daemonState?.cachedHealth) {
      daemonState.cachedHealth = { ...daemonState.cachedHealth, registry_state: ack.registry_state || 'ready' }
    }
    return {
      ok: true,
      mode: 'shared',
      reconciled: true,
      ref,
      envGeneration: accountEnv.env_generation,
      socketPath: shared.socketPath,
      tokenPath: shared.tokenPath,
      token: shared.token,
      deviceId: identity.deviceId,
      clientEnvironment: identity.clientEnvironment,
      telemetryRuntime: identity.telemetryRuntime,
      accountEnv,
      health: daemonState?.cachedHealth || shared.health,
      describe: shared.describe,
    }
  }

  const nextGen = prevGen + 1
  let { accountEnv, identity } = buildSharedAccountEnv(projectRoot, vm, opts, nextGen, prevGen)
  let putRes = await upsertCodexAccount(target, ref, accountEnv, { timeoutMs: opts.timeoutMs ?? 5000 })

  // Handle kernel restarted / empty mid-flight (503 registry_not_ready).
  if (!putRes.ok && putRes.status === 503 && putRes.code === 'registry_not_ready') {
    const existingAccounts = []
    for (const [knownRef, entry] of sharedAccountState.entries()) {
      if (entry.socketPath === shared.socketPath && knownRef !== ref) {
        existingAccounts.push(entry.accountEnv)
      }
    }
    const rec = await reconcileCodexAccounts(
      target,
      { accounts: [...existingAccounts, accountEnv] },
      { timeoutMs: opts.timeoutMs ?? 10_000 },
    )
    if (!rec.ok) return rec
    putRes = { ok: true, status: 200, ref, env_generation: accountEnv.env_generation }
    if (daemonState?.cachedHealth) {
      daemonState.cachedHealth = { ...daemonState.cachedHealth, registry_state: rec.registry_state || 'ready' }
    }
  } else if (
    !putRes.ok &&
    putRes.status === 409 &&
    (putRes.code === 'generation_conflict' || putRes.code === 'stale_generation')
  ) {
    // Adopted a detached shared daemon whose registry already holds a higher generation for this ref.
    const listed = await listSharedCodexAccounts(target, { timeoutMs: opts.timeoutMs ?? 5000 })
    const row = listed.ok ? listed.accounts?.find((a) => a.ref === ref) : null
    const kernelGen = Number(row?.env_generation || 0)
    const bumpedGen = Math.max(kernelGen, nextGen) + 1
    const rebuilt = buildSharedAccountEnv(projectRoot, vm, opts, bumpedGen, kernelGen)
    accountEnv = rebuilt.accountEnv
    identity = rebuilt.identity
    putRes = await upsertCodexAccount(target, ref, accountEnv, { timeoutMs: opts.timeoutMs ?? 5000 })
  }

  if (!putRes.ok) return putRes

  const finalGen = Number(putRes.env_generation || accountEnv.env_generation)
  accountEnv.env_generation = finalGen
  sharedAccountState.set(ref, {
    envGeneration: finalGen,
    accountEnv,
    deviceId: identity.deviceId,
    clientEnvironment: identity.clientEnvironment,
    telemetryRuntime: identity.telemetryRuntime,
    credentialPath: accountEnv.credential_path,
    socketPath: shared.socketPath,
  })
  syncSlotConfigMetaFromShared(ref, accountEnv, identity, opts.routing)
  return {
    ok: true,
    mode: 'shared',
    ref,
    envGeneration: finalGen,
    socketPath: shared.socketPath,
    tokenPath: shared.tokenPath,
    token: shared.token,
    deviceId: identity.deviceId,
    clientEnvironment: identity.clientEnvironment,
    telemetryRuntime: identity.telemetryRuntime,
    accountEnv,
    health: daemonState?.cachedHealth || shared.health,
    describe: shared.describe,
  }
}

export async function removeSharedCodexAccount(vmIdOrVm, opts = {}) {
  const ref = String(typeof vmIdOrVm === 'object' ? vmIdOrVm?.id : vmIdOrVm || '').trim()
  if (!ref) return { ok: false, reason: 'invalid_ref' }
  const cached = sharedAccountState.get(ref)
  const key =
    opts.vmsDir || opts.projectRoot || opts.configPath || opts.socketPath
      ? sharedCodexKernelPaths(opts).configPath
      : activeSharedKey
  const state = key ? sharedDaemons.get(key) || null : null
  const socketPath = opts.socketPath || cached?.socketPath || state?.paths?.socketPath || null
  const token = opts.token || state?.token || ''
  const tokenPath = opts.tokenPath || state?.paths?.tokenPath || null
  sharedAccountState.delete(ref)
  latestSlotConfigMeta.delete(ref)
  invalidateCodexKernelHealthCache(ref)
  if (!socketPath || !fs.existsSync(socketPath)) {
    return { ok: true, removed: false, ref }
  }
  const target = { mode: 'shared', socketPath, tokenPath, token }
  let envGeneration = Number(opts.envGeneration ?? opts.env_generation ?? cached?.envGeneration ?? 0)
  if (!(envGeneration >= 1)) {
    const listed = await listSharedCodexAccounts(target, { timeoutMs: opts.timeoutMs ?? 3000 })
    const row = listed.ok ? listed.accounts?.find((a) => a.ref === ref) : null
    envGeneration = Number(row?.env_generation || 1)
  }
  const res = await deleteCodexAccount(target, ref, {
    env_generation: envGeneration,
    force: opts.force !== false,
    timeoutMs: opts.timeoutMs ?? 5000,
  })
  return { ...res, removed: res.ok }
}

function normalizeEnsureArgs(execOrVm, opts = {}) {
  const isVmOnly = execOrVm && !execOrVm.homeDir && !execOrVm.vmId && typeof execOrVm.id === 'string'
  if (isVmOnly) {
    const projectRoot = resolveProjectRootFromExecOrOpts(null, opts)
    return {
      exec: {
        vmId: execOrVm.id,
        homeDir: path.join(projectRoot, 'vms', execOrVm.id, 'cli-home'),
        vm: execOrVm,
      },
      vm: execOrVm,
      vmId: execOrVm.id,
      projectRoot,
    }
  }
  const vmId = String(execOrVm?.vmId || execOrVm?.vm?.id || '').trim()
  const projectRoot = resolveProjectRootFromExecOrOpts(execOrVm, opts)
  const cachedMeta = latestSlotConfigMeta.get(vmId)
  const vm = execOrVm?.vm || cachedMeta?.vm || (vmId ? { id: vmId } : null)
  return { exec: execOrVm, vm, vmId, projectRoot }
}

export function ensureCodexKernel(execOrVm, opts = {}) {
  const { exec, vm, vmId, projectRoot } = normalizeEnsureArgs(execOrVm, opts)
  const previous = ensuring.get(vmId)
  // Serialize starts per slot, re-evaluating each caller's own lease and current users.
  const run = previous
    ? previous.catch(() => {}).then(() => ensureCodexKernelOnce(exec, vm, vmId, projectRoot, opts))
    : ensureCodexKernelOnce(exec, vm, vmId, projectRoot, opts)
  const pending = run.finally(() => {
    if (ensuring.get(vmId) === pending) ensuring.delete(vmId)
  })
  ensuring.set(vmId, pending)
  return pending
}

async function ensureCodexKernelOnce(exec, vm, vmId, projectRoot, opts = {}) {
  const wantShared = opts.mode === 'shared' || (opts.mode !== 'per-slot' && getCodexKernelMode() === 'shared')
  if (wantShared && vm?.id) {
    const inFlight = effectiveCodexInFlight(vmId)
    const ownSeat = ownsCodexKernelInFlight(vmId, opts.requestLease) ? 1 : 0
    const perSlotBusy = hasResidualPerSlotKernel(projectRoot, vmId) && inFlight > ownSeat
    const perSlotOverlap =
      hasResidualPerSlotKernel(projectRoot, vmId) && !starts.has(vmId) && (isOverlap() || handoverRole() !== 'leader')
    if (!perSlotBusy && !perSlotOverlap) {
      const upserted = await upsertSharedCodexAccount(vm, { ...opts, projectRoot, exec })
      if (upserted.ok) {
        return {
          ok: true,
          mode: 'shared',
          socketPath: upserted.socketPath,
          tokenPath: upserted.tokenPath,
          token: upserted.token,
          accountRef: upserted.ref,
          envGeneration: upserted.envGeneration,
          deviceId: upserted.deviceId,
          clientEnvironment: upserted.clientEnvironment,
          telemetryRuntime: upserted.telemetryRuntime,
          health: upserted.health,
          describe: upserted.describe,
          reused: Boolean(upserted.cached),
        }
      }
      if (
        !upserted.fallbackToPerSlot &&
        upserted.reason !== 'per_slot_busy' &&
        upserted.reason !== 'controller_overlap'
      ) {
        // Real operational error (e.g. bin_missing, proxy required); do not mask it unless abi2_unsupported.
        if (upserted.reason === 'bin_missing') return upserted
      }
    }
  }
  return ensurePerSlotCodexKernelOnce(exec, opts)
}

async function ensurePerSlotCodexKernelOnce(
  exec,
  {
    timeoutMs = 8000,
    healthCacheTtlMs = DEFAULT_HEALTH_CACHE_TTL_MS,
    forceHealthCheck = false,
    requestLease = null,
  } = {},
) {
  const vmId = exec?.vmId
  const stopping = stops.get(vmId)
  if (stopping) {
    const stopped = await stopping
    if (!stopped.ok) return stopped
  }
  const bin = bundledCodexKernelPath()
  if (!bin) return { ok: false, reason: 'bin_missing' }
  const paths = codexKernelPaths(exec)
  if (!paths.configPath) return { ok: false, reason: 'config_missing' }
  const meta = startedMeta.get(vmId) || null
  const trackedChild = starts.get(vmId)
  const trackedAlive = !childHasExited(trackedChild) && meta?.configPath === paths.configPath
  const cachedCfg = configWriteCache.get(paths.configPath) || null
  const wanted = cachedCfg?.maxRequestBytes || configRequestBytes(paths.configPath)
  const stamped = (trackedAlive && meta?.stampedLimit) || readLimitStamp(paths.configPath)
  const binDigest = codexKernelBinDigest(bin)
  const stampedBinDigest = (trackedAlive && meta?.binDigest) || readBinStamp(paths.configPath)
  const inFlight = effectiveCodexInFlight(vmId)
  const ownSeat = ownsCodexKernelInFlight(vmId, requestLease) ? 1 : 0
  // A successor's local count cannot see the draining controller. Only recycle
  // while exclusive, including legacy kernels without a digest/PID record.
  const stale =
    !stampedBinDigest || shouldRecycleCodexKernel({ wanted, stamped, inFlight, binDigest, stampedBinDigest })
  if (stale && inFlight <= ownSeat && !isOverlap() && handoverRole() === 'leader') {
    const stopped = await stopPerSlotCodexKernel(exec)
    if (!stopped.ok) return stopped
  } else if (trackedAlive && !forceHealthCheck && healthCacheTtlMs > 0) {
    const cachedHealth = getCachedCodexKernelHealth(vmId, paths.socketPath, healthCacheTtlMs)
    if (cachedHealth) {
      supervisorStats.healthCacheHits += 1
      return { ok: true, mode: 'per-slot', reused: true, cachedHealth: true, health: cachedHealth }
    }
  }
  const live = await waitForHealth(exec, Math.min(800, Math.max(200, Number(timeoutMs) || 800)))
  if (live.ok) {
    if (trackedAlive) recordCodexKernelHealthCache(vmId, paths.socketPath, live.health)
    return { ok: true, mode: 'per-slot', reused: true, health: live.health }
  }
  const current = starts.get(vmId)
  if (!childHasExited(current)) {
    const waited = await waitForHealth(exec, timeoutMs)
    if (waited.ok) recordCodexKernelHealthCache(vmId, paths.socketPath, waited.health)
    return waited.ok ? { ...waited, mode: 'per-slot' } : waited
  }
  // A slow or unhealthy listener still owns the path; never unlink its live socket.
  if (!['ENOENT', 'ECONNREFUSED'].includes(live.health?.code)) return live
  try {
    if (paths.socketPath) fs.unlinkSync(paths.socketPath)
  } catch {}
  clearCodexKernelSocketCache(paths.socketPath)
  invalidateCodexKernelHealthCache(vmId)
  const child = spawn(bin, [paths.configPath], {
    env: kernelEnv(),
    stdio: 'ignore',
    detached: true,
  })
  child.unref()
  child.once('exit', () => {
    invalidateCodexKernelHealthCache(vmId)
    if (starts.get(vmId) === child) {
      starts.delete(vmId)
      startedMeta.delete(vmId)
    }
  })
  starts.set(vmId, child)
  startedMeta.set(vmId, {
    binDigest,
    stampedLimit: wanted,
    socketPath: paths.socketPath,
    configPath: paths.configPath,
  })
  writeLimitStamp(paths.configPath, wanted)
  writeBinStamp(paths.configPath, binDigest)
  const ready = await waitForHealth(exec, timeoutMs)
  if (ready.ok) recordCodexKernelHealthCache(vmId, paths.socketPath, ready.health)
  return ready.ok ? { ...ready, mode: 'per-slot' } : ready
}

async function waitForHealth(exec, timeoutMs) {
  const deadline = Date.now() + Math.max(200, Number(timeoutMs) || 8000)
  let last = { ok: false, reason: 'not_ready' }
  while (Date.now() < deadline) {
    supervisorStats.healthProbes += 1
    last = await codexKernelHealth(exec, { timeoutMs: 500 }).catch((error) => ({
      ok: false,
      reason: 'health_error',
      error: String(error.message || error),
    }))
    if (last?.ok || Number(last?.status) === 200) return { ok: true, health: last }
    await new Promise((r) => setTimeout(r, 100))
  }
  return { ok: false, reason: 'health_timeout', health: last }
}

export function stopCodexKernel(vmIdOrVm, opts = {}) {
  const vmId = String(typeof vmIdOrVm === 'object' ? vmIdOrVm?.id || vmIdOrVm?.vmId : vmIdOrVm || '').trim()
  if (!vmId) return null
  invalidateCodexKernelHealthCache(vmId)
  if (sharedAccountState.has(vmId)) {
    removeSharedCodexAccount(vmId, opts).catch(() => {})
  }
  const child = starts.get(vmId)
  if (child) {
    try {
      child.kill('SIGTERM')
    } catch {}
    starts.delete(vmId)
    startedMeta.delete(vmId)
  }
  return child || null
}

/**
 * Stop tracked Codex kernels (per-slot and shared ABI 2) whose on-disk binary
 * changed while idle (inFlight === 0). Busy slots keep serving and recycle
 * lazily once idle.
 */
export async function recycleStaleCodexKernels({
  termMs = 2000,
  killMs = 1000,
  getInFlight = null,
  projectRoot = null,
} = {}) {
  const bin = codexKernelBinPath()
  const currentDigest = codexKernelBinDigest(bin)
  if (!currentDigest) return { recycled: [], deferred: [], failed: [] }
  const recycled = []
  const deferred = []
  const failed = []

  // 1. Check shared ABI 2 daemon(s) for binary change.
  const sharedCandidates = new Map([...sharedDaemons].map(([k, s]) => [k, s]))
  if (projectRoot) {
    const sharedPaths = sharedCodexKernelPaths({ projectRoot })
    if (!sharedCandidates.has(sharedPaths.configPath) && fs.existsSync(sharedPaths.socketPath)) {
      sharedCandidates.set(sharedPaths.configPath, {
        paths: sharedPaths,
        binDigest: readStampFile(sharedPaths.binStampPath),
      })
    }
  }
  for (const [, state] of sharedCandidates) {
    if (state.binDigest === currentDigest) continue
    const totalInFlight = Math.max(
      getTotalCodexKernelInFlight(),
      typeof getInFlight === 'function' ? Number(getInFlight('shared')) || 0 : 0,
    )
    if (totalInFlight > 0 || isOverlap() || handoverRole() !== 'leader') {
      deferred.push('shared')
      continue
    }
    const res = await stopSharedCodexKernel({
      vmsDir: state.paths.vmsDir,
      configPath: state.paths.configPath,
      socketPath: state.paths.socketPath,
      tokenPath: state.paths.tokenPath,
      termMs,
      killMs,
    })
    if (res.ok && res.stopped) recycled.push('shared')
    else if (!res.ok) failed.push('shared')
  }

  // ABI 1 slots always use the bundled binary.
  const perSlotDigest = codexKernelBinDigest(bundledCodexKernelPath())
  const candidates = new Map([...startedMeta].map(([vmId, meta]) => [vmId, { ...meta }]))
  if (projectRoot) {
    let ids = []
    try {
      ids = fs.readdirSync(path.join(projectRoot, 'vms'))
    } catch {}
    for (const vmId of ids) {
      if (vmId === 'run') continue
      const runDir = path.join(projectRoot, 'vms', vmId, 'run')
      const configPath = path.join(runDir, 'codex-kernel.json')
      if (!candidates.has(vmId) && fs.existsSync(configPath)) {
        candidates.set(vmId, {
          configPath,
          socketPath: path.join(runDir, 'codex-kernel.sock'),
          binDigest: readBinStamp(configPath),
        })
      }
    }
  }
  for (const [vmId, meta] of candidates) {
    if (!perSlotDigest || meta.binDigest === perSlotDigest) continue
    const inFlight = Math.max(
      getCodexKernelInFlight(vmId),
      typeof getInFlight === 'function' ? getInFlight(vmId) : effectiveCodexInFlight(vmId),
    )
    if (inFlight > 0 || stops.has(vmId) || isOverlap() || handoverRole() !== 'leader') {
      deferred.push(vmId)
      continue
    }
    const exec = { vmId, homeDir: path.join(path.dirname(path.dirname(meta.configPath)), 'cli-home') }
    const result = await stopPerSlotCodexKernel(exec, { termMs, killMs })
    if (result.ok && result.stopped) recycled.push(vmId)
    else if (!result.ok) failed.push(vmId)
  }
  if (isOverlap() && handoverRole() === 'leader') {
    deferUntilExclusive('codex-kernel-recycle', () =>
      recycleStaleCodexKernels({ termMs, killMs, getInFlight, projectRoot }),
    )
  }
  return { recycled, deferred, failed }
}

/**
 * Which live kernel this process tracks for the VM: `'per-slot'` (a spawned ABI 1 child that has
 * not exited, e.g. after a shared → per-slot fallback), `'shared'` (an account this process
 * registered on a shared daemon it still runs), or `null`. Read-only.
 */
export function codexKernelOwner(vmId) {
  if (!childHasExited(starts.get(vmId))) return 'per-slot'
  const entry = sharedAccountState.get(String(vmId || '').trim())
  if (!entry) return null
  for (const state of sharedDaemons.values()) {
    if (state.paths?.socketPath === entry.socketPath && !childHasExited(state.child)) return 'shared'
  }
  return null
}

/** A child this process spawned for the VM (or shared daemon owning it) that has not exited. */
export function codexKernelTracked(vmId) {
  return codexKernelOwner(vmId) !== null
}

export function stopAllCodexKernels() {
  for (const vmId of [...starts.keys()]) stopCodexKernel(vmId)
  for (const [key, state] of [...sharedDaemons.entries()]) {
    if (state.child && !childHasExited(state.child)) {
      try {
        state.child.kill('SIGTERM')
      } catch {}
    }
    sharedDaemons.delete(key)
  }
  sharedAccountState.clear()
  activeSharedKey = null
}
