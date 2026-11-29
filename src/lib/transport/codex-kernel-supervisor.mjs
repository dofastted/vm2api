/**
 * Host-side Codex kernel lifecycle. Dedicated Codex VMs listen on
 * vms/<id>/run/codex-kernel.sock; Claude workers are never reused.
 */
import { spawn, execFile } from 'node:child_process'
import { promisify } from 'node:util'
import { fileURLToPath } from 'node:url'
import crypto from 'node:crypto'
import fs from 'node:fs'
import path from 'node:path'
import { boundProxyUrl, isLocalEgressProxy, localEgressProxyUrl } from '../vm/egress.mjs'
import { vmNodeId } from '../cluster/placement.mjs'
import { assertProxyAllowed } from '../vm/proxy-policy.mjs'
import { maxRequestBytes } from '../core/config.mjs'
import { deferUntilExclusive, handoverRole, isOverlap } from '../core/handover.mjs'
import { openAIRuntimeSignals } from '../pool/openai-account-runtime.mjs'
import {
  clearCodexKernelSocketCache,
  codexKernelHealth,
  codexKernelPaths,
  getCachedCodexKernelHealth,
  getCodexKernelInFlight,
  ownsCodexKernelInFlight,
  invalidateCodexKernelHealthCache,
  recordCodexKernelHealthCache,
} from './codex-kernel-client.mjs'
import { computedUpstreamTransport, normalizeCodexRouting } from '../protocol/codex-route.mjs'

const DEFAULT_HEALTH_CACHE_TTL_MS = 5_000
const starts = new Map()
const ensuring = new Map()
const runFile = promisify(execFile)
const ownerHelper = fileURLToPath(new URL('../../../scripts/codex-kernel-owner.py', import.meta.url))
const startedMeta = new Map()
const stops = new Map()
const binDigestCache = new Map()
const configWriteCache = new Map()
const supervisorStats = {
  configCacheHits: 0,
  configWrites: 0,
  healthCacheHits: 0,
  healthProbes: 0,
}

export function codexKernelSupervisorStats() {
  return { ...supervisorStats }
}

export function resetCodexKernelSupervisorCachesForTests() {
  configWriteCache.clear()
  binDigestCache.clear()
  invalidateCodexKernelHealthCache()
  supervisorStats.configCacheHits = 0
  supervisorStats.configWrites = 0
  supervisorStats.healthCacheHits = 0
  supervisorStats.healthProbes = 0
}

function effectiveCodexInFlight(vmId) {
  return Math.max(getCodexKernelInFlight(vmId), openAIRuntimeSignals(vmId).inFlight)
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

export function codexKernelBinPath() {
  const env = existingBin(process.env.KIN_CODEX_KERNEL_BIN)
  if (env) return env
  const kernel = String(process.env.KIN_KERNEL_BIN || process.env.KIN_API_KERNEL_BIN || '').trim()
  if (kernel) {
    const sibling = existingBin(path.join(path.dirname(kernel), 'kin-codex-kernel'))
    if (sibling) return sibling
  }
  return existingBin(path.resolve('bin/kin-codex-kernel'))
}

/** Per-hop policy keeps settings live without interrupting another request's kernel. */
export function codexKernelRequestOptions(routing = {}, vm = null) {
  const codex = normalizeCodexRouting(routing.codex)
  const guest = vm?.runtime
  const telemetryRuntime =
    guest?.identity_collected_at && guest.guest_platform && guest.guest_os_version && guest.guest_arch
      ? {
          runtime_os: guest.guest_platform,
          runtime_os_version: guest.guest_os_version,
          runtime_arch: guest.guest_arch,
        }
      : null
  return {
    upstream_transport: computedUpstreamTransport(routing),
    user_agent: codex.user_agent,
    client_features: codex.client_features.enabled === true,
    analytics: codex.analytics.enabled === true,
    telemetry_runtime: telemetryRuntime,
  }
}

export function writeCodexKernelConfig(projectRoot, vm, { token, proxyUrl, proxyRequired, routing } = {}) {
  if (!projectRoot || !vm?.id) return null
  assertProxyAllowed(vm.proxy)
  if (proxyUrl) assertProxyAllowed({ url: proxyUrl })
  const runDir = path.join(projectRoot, 'vms', vm.id, 'run')
  const socketPath = path.join(runDir, 'codex-kernel.sock')
  const configPath = path.join(runDir, 'codex-kernel.json')
  const tokenPath = path.join(runDir, 'internal.token')
  const credentialPath = path.join(projectRoot, 'vms', vm.id, 'codex-credentials.json')
  const installationPath = path.join(runDir, 'codex-installation-id')
  const cached = configWriteCache.get(configPath) || null
  const trackedAlive = !childHasExited(starts.get(vm.id)) && startedMeta.get(vm.id)?.configPath === configPath
  const local = isLocalEgressProxy(vm?.proxy)
  // Only a slot on this host treats local egress as the deployment proxy.
  // A node slot is handed that node's forwarder; replacing it would exit from here.
  const hostLocal = local && !vmNodeId(vm)
  const proxy = hostLocal ? localEgressProxyUrl() : String(proxyUrl || boundProxyUrl(vm?.proxy) || '').trim()
  // A configured deployment proxy is this slot's exit: fail closed instead of going direct.
  const required = hostLocal ? !!proxy : proxyRequired == null ? !!proxy : !!proxyRequired
  const explicitToken = String(token || '').trim()

  if (cached && (trackedAlive || fs.existsSync(configPath))) {
    const secret = explicitToken || cached.secret
    const deviceId = cached.deviceId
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
      ...codexKernelRequestOptions(routing, vm),
      test_endpoints: process.env.KIN_CODEX_TEST_ENDPOINTS === '1',
    }
    const nextConfigText = JSON.stringify(config, null, 2) + '\n'
    if (cached.configText === nextConfigText && cached.secret === secret) {
      supervisorStats.configCacheHits += 1
      return { runDir, socketPath, configPath, credentialPath, tokenPath, installationId: deviceId }
    }
    fs.mkdirSync(runDir, { recursive: true, mode: 0o700 })
    if (cached.secret !== secret) {
      fs.writeFileSync(tokenPath, secret + '\n', { mode: 0o600 })
    }
    fs.writeFileSync(configPath, nextConfigText, { mode: 0o600 })
    configWriteCache.set(configPath, { secret, deviceId, configText: nextConfigText, maxRequestBytes: limitBytes })
    supervisorStats.configWrites += 1
    invalidateCodexKernelHealthCache(vm.id)
    return { runDir, socketPath, configPath, credentialPath, tokenPath, installationId: deviceId }
  }

  fs.mkdirSync(runDir, { recursive: true, mode: 0o700 })
  let secret = explicitToken
  if (!secret) {
    try {
      secret = fs.readFileSync(tokenPath, 'utf8').trim()
    } catch {}
  }
  if (!secret) secret = crypto.randomBytes(24).toString('hex')
  fs.writeFileSync(tokenPath, secret + '\n', { mode: 0o600 })
  let deviceId = ''
  try {
    deviceId = fs.readFileSync(installationPath, 'utf8').trim()
  } catch (error) {
    if (error.code !== 'ENOENT') throw error
  }
  // Official installation identity is a random UUID, never a VM or hardware fingerprint.
  if (!/^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/i.test(deviceId)) {
    deviceId = crypto.randomUUID()
    fs.writeFileSync(installationPath, `${deviceId}\n`, { mode: 0o600 })
  }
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
    ...codexKernelRequestOptions(routing, vm),
    test_endpoints: process.env.KIN_CODEX_TEST_ENDPOINTS === '1',
  }
  const configText = JSON.stringify(config, null, 2) + '\n'
  fs.writeFileSync(configPath, configText, { mode: 0o600 })
  configWriteCache.set(configPath, { secret, deviceId, configText, maxRequestBytes: limitBytes })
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

/** Explicit reload must stop the host process, not just its slot container. */
export function stopCodexKernelAndWait(exec, opts = {}) {
  const vmId = exec?.vmId
  if (stops.has(vmId)) return stops.get(vmId)
  invalidateCodexKernelHealthCache(vmId)
  const pending = (async () => {
    const child = starts.get(vmId)
    const paths = codexKernelPaths(exec)
    if (!child) {
      const health = await codexKernelHealth(exec, { timeoutMs: 500 })
      if (health.code === 'ENOENT' || health.code === 'ECONNREFUSED') return { ok: true, stopped: false }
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

export function ensureCodexKernel(exec, opts = {}) {
  const vmId = exec?.vmId
  const previous = ensuring.get(vmId)
  // Serialize starts, but re-evaluate each caller's own lease and current users.
  const run = previous
    ? previous.catch(() => {}).then(() => ensureCodexKernelOnce(exec, opts))
    : ensureCodexKernelOnce(exec, opts)
  const pending = run.finally(() => {
    if (ensuring.get(vmId) === pending) ensuring.delete(vmId)
  })
  ensuring.set(vmId, pending)
  return pending
}

async function ensureCodexKernelOnce(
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
  const bin = codexKernelBinPath()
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
    const stopped = await stopCodexKernelAndWait(exec)
    if (!stopped.ok) return stopped
  } else if (trackedAlive && !forceHealthCheck && healthCacheTtlMs > 0) {
    const cachedHealth = getCachedCodexKernelHealth(vmId, paths.socketPath, healthCacheTtlMs)
    if (cachedHealth) {
      supervisorStats.healthCacheHits += 1
      return { ok: true, reused: true, cachedHealth: true, health: cachedHealth }
    }
  }
  const live = await waitForHealth(exec, Math.min(800, Math.max(200, Number(timeoutMs) || 800)))
  if (live.ok) {
    if (trackedAlive) recordCodexKernelHealthCache(vmId, paths.socketPath, live.health)
    return { ok: true, reused: true, health: live.health }
  }
  const current = starts.get(vmId)
  if (!childHasExited(current)) {
    const waited = await waitForHealth(exec, timeoutMs)
    if (waited.ok) recordCodexKernelHealthCache(vmId, paths.socketPath, waited.health)
    return waited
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
  return ready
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

export function stopCodexKernel(vmId) {
  invalidateCodexKernelHealthCache(vmId)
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
 * Stop tracked Codex kernels whose on-disk binary changed while idle (inFlight === 0).
 * Busy slots keep serving and recycle lazily in ensureCodexKernel once idle.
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
  const candidates = new Map([...startedMeta].map(([vmId, meta]) => [vmId, { ...meta }]))
  if (projectRoot) {
    let ids = []
    try {
      ids = fs.readdirSync(path.join(projectRoot, 'vms'))
    } catch {}
    for (const vmId of ids) {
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
    if (meta.binDigest === currentDigest) continue
    const inFlight = Math.max(
      getCodexKernelInFlight(vmId),
      typeof getInFlight === 'function' ? getInFlight(vmId) : effectiveCodexInFlight(vmId),
    )
    if (inFlight > 0 || stops.has(vmId) || isOverlap() || handoverRole() !== 'leader') {
      deferred.push(vmId)
      continue
    }
    const exec = { vmId, homeDir: path.join(path.dirname(path.dirname(meta.configPath)), 'cli-home') }
    const result = await stopCodexKernelAndWait(exec, { termMs, killMs })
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

/** A child this process spawned for the VM that has not exited (it may still be starting or hung). */
export function codexKernelTracked(vmId) {
  return !childHasExited(starts.get(vmId))
}

export function stopAllCodexKernels() {
  for (const vmId of [...starts.keys()]) stopCodexKernel(vmId)
}
