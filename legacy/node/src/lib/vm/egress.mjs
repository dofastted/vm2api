/**
 * Remote SOCKS5: one docker net per proxy, kin-egress REDIRECTs that bridge.
 * Local egress (`px-local` / scheme=local) is the host default route. Do not
 * start kin-egress and do not treat a missing helper as "no proxy".
 * Slot start still attaches a masquerade net so the container is not on a
 * redirected SOCKS bridge.
 */
import { execFile, execFileSync, spawn } from 'node:child_process'
import { deferUntilExclusive, isOverlap } from '../core/handover.mjs'
import crypto from 'node:crypto'
import fs from 'node:fs'
import path from 'node:path'
import { promisify } from 'node:util'
import { getDb, isDbOpen } from '../db/database.mjs'
import { ProxiesRepo } from '../db/repos/proxies-repo.mjs'
import { SettingsRepo } from '../db/repos/settings-repo.mjs'
import { toHostPath } from './host-path.mjs'
import { resolvePackagedBin } from './vm-file.mjs'
import { socksEndpoint, socksProxyUrl } from './socks-address.mjs'
import { assertProxyAllowed, proxyBlockedReason } from './proxy-policy.mjs'
import { collectTakenSubnets, createSubnetAllocator, gatewayOf, parseCidr, subnetPoolConfig } from './subnet-pool.mjs'
import {
  allocateSharedSubnet,
  assignSharedIp,
  isSharedModeVm,
  mergeSharedRoute,
  pruneSharedRoutes,
  routesAsMembers,
  normalizeNetworkMode,
  sharedBridgeName,
  sharedIpOf,
  sharedChainName,
  sharedEgressId,
  sharedNetworkName,
  sharedNodeIdForVm,
  sharedRoutes,
  unroutedMembers,
} from './shared-egress.mjs'

const CLUSTER_AMD64_BIN_DIR = '/opt/vm2api/cluster-bin-amd64'
const warnedRustFallback = new Set()
const warnedUnknownEngine = new Set()

/**
 * Normalize `KIN_EGRESS_ENGINE` (`rust` | `go`). Defaults to `rust` (`bin/kin-proxy`).
 * Set `KIN_EGRESS_ENGINE=go` for one-line instant rollback to Go `bin/kin-egress`.
 * Emits a one-shot warning for unknown non-empty values so typos (e.g. `golang`)
 * are not mistaken for an active rollback.
 */
export function resolveEgressEngine(env = process.env, { warn = (msg) => console.warn(msg) } = {}) {
  const raw = String(env?.KIN_EGRESS_ENGINE || '')
    .trim()
    .toLowerCase()
  if (raw === 'go') return { engine: 'go', explicit: true }
  if (raw === 'rust') return { engine: 'rust', explicit: true }
  if (raw && !warnedUnknownEngine.has(raw)) {
    warnedUnknownEngine.add(raw)
    warn(`[egress] unknown KIN_EGRESS_ENGINE=${JSON.stringify(raw)}; expected "rust" or "go", defaulting to "rust".`)
  }
  return { engine: 'rust', explicit: false }
}

/** Infer engine from an explicit binary path basename, falling back to `KIN_EGRESS_ENGINE`. */
export function isRustEgressBin(binPath, env = process.env) {
  const base = path.basename(String(binPath || '').trim()).toLowerCase()
  if (base.startsWith('kin-proxy')) return true
  if (base.startsWith('kin-egress')) return false
  return resolveEgressEngine(env).engine === 'rust'
}

/** Reset deduplicated fallback warning state (for deterministic unit tests). */
export function resetEgressEngineFallbackWarnings() {
  warnedRustFallback.clear()
  warnedUnknownEngine.clear()
}

/**
 * SSOT egress helper binary selector shared by local control plane, remote node
 * uploaders (`remote-slot-files.mjs`), and slot image builders (`slot-image.mjs`).
 *
 * Precedence:
 *   1. Explicit `KIN_CLUSTER_EGRESS_BIN` (when `cluster: true`) or `KIN_EGRESS_BIN` always wins.
 *   2. `KIN_EGRESS_ENGINE=go` -> forces Go `bin/kin-egress` (one-line rollback).
 *   3. Explicit `KIN_EGRESS_ENGINE=rust` -> forces Rust `bin/kin-proxy` (fail-closed if missing).
 *   4. Default (`rust`, unset) -> prefers `bin/kin-proxy`; if missing and `bin/kin-egress` exists,
 *      warns once and smoothly falls back to `bin/kin-egress` for unbuilt dev trees / rolling upgrades.
 *
 * When `cluster: true` on an ARM64 control plane where `cluster-bin-amd64` exists, search is
 * confined to amd64 cluster bins so an aarch64 binary is never pushed to an amd64 remote node.
 */
export function resolveEgressBin({
  projectRoot = '',
  env = process.env,
  cluster = false,
  includeRepoRoot = false,
  includeSystemBins = true,
  arch = process.arch,
  exists = fs.existsSync,
  warn = (msg) => console.warn(msg),
} = {}) {
  if (cluster) {
    const clusterOverride = String(env?.KIN_CLUSTER_EGRESS_BIN || '').trim()
    if (clusterOverride) {
      return {
        ok: true,
        bin: clusterOverride,
        engine: isRustEgressBin(clusterOverride, env) ? 'rust' : 'go',
        source: 'env:KIN_CLUSTER_EGRESS_BIN',
        fallback: false,
      }
    }
  }
  const explicitBin = String(env?.KIN_EGRESS_BIN || '').trim()
  if (explicitBin) {
    return {
      ok: true,
      bin: explicitBin,
      engine: isRustEgressBin(explicitBin, env) ? 'rust' : 'go',
      source: 'env:KIN_EGRESS_BIN',
      fallback: false,
    }
  }

  const projectClusterDir = projectRoot ? path.join(projectRoot, 'cluster-bin-amd64') : ''
  const useClusterAmd64Only =
    cluster &&
    ((projectClusterDir && exists(projectClusterDir)) ||
      (includeSystemBins && arch === 'arm64' && exists(CLUSTER_AMD64_BIN_DIR)))

  const candidatesFor = (binName) => {
    const out = []
    if (cluster) {
      if (projectClusterDir && exists(projectClusterDir)) out.push(path.join(projectClusterDir, binName))
      if (includeSystemBins && exists(CLUSTER_AMD64_BIN_DIR)) out.push(path.join(CLUSTER_AMD64_BIN_DIR, binName))
      if (useClusterAmd64Only) return out
    }
    if (projectRoot) out.push(path.join(projectRoot, 'bin', binName))
    if (includeRepoRoot) {
      const repoBin = resolvePackagedBin(binName, {
        projectRoot: '',
        includeRepoRoot: true,
        includeSystemBins: false,
        fallback: '',
      })
      if (repoBin) out.push(repoBin)
    }
    if (includeSystemBins) {
      out.push(`/opt/vm2api/bin/${binName}`, `/opt/kin-gateway/bin/${binName}`)
    }
    return out
  }

  const defaultPathFor = (binName) => candidatesFor(binName)[0] || `/opt/vm2api/bin/${binName}`
  const findExisting = (binName) => candidatesFor(binName).find((p) => exists(p)) || ''
  const { engine, explicit } = resolveEgressEngine(env, { warn })

  if (engine === 'go') {
    const goBin = findExisting('kin-egress') || defaultPathFor('kin-egress')
    return { ok: true, bin: goBin, engine: 'go', source: 'engine:go', fallback: false }
  }

  const rustBin = findExisting('kin-proxy')
  if (rustBin) {
    return {
      ok: true,
      bin: rustBin,
      engine: 'rust',
      source: explicit ? 'engine:rust' : 'default:rust',
      fallback: false,
    }
  }

  const expectedRust = defaultPathFor('kin-proxy')
  if (explicit) {
    return {
      ok: false,
      bin: expectedRust,
      engine: 'rust',
      source: 'engine:rust',
      fallback: false,
      code: 'egress_rust_binary_missing',
      error: `KIN_EGRESS_ENGINE=rust requested but kin-proxy binary not found: ${expectedRust}`,
    }
  }

  const fallbackGo = findExisting('kin-egress')
  if (fallbackGo) {
    const warnKey = `${cluster ? 'cluster' : 'local'}:${projectRoot || 'default'}`
    if (!warnedRustFallback.has(warnKey)) {
      warnedRustFallback.add(warnKey)
      warn(
        `[egress] kin-proxy binary not found (${expectedRust}); falling back to Go ${fallbackGo}. Build bin/kin-proxy or set KIN_EGRESS_ENGINE=go to silence.`,
      )
    }
    return { ok: true, bin: fallbackGo, engine: 'go', source: 'fallback:go', fallback: true }
  }

  return { ok: true, bin: expectedRust, engine: 'rust', source: 'default:rust', fallback: false }
}

export const EGRESS_BIN = resolveEgressBin({ warn: () => {} }).bin

function egressBinFor(projectRoot) {
  return resolveEgressBin({ projectRoot, warn: () => {} }).bin
}
export const LOCAL_EGRESS_ID = 'px-local'

/**
 * Descriptor ceiling for a helper container. See the `--ulimit` comment in
 * egressContainerSpec for why it is a constant rather than a function of how
 * many VMs the helper serves.
 */
export const EGRESS_NOFILE = 1048576

export { sharedIpOf }

const LOCAL_EGRESS_NODE_PREFIX = `${LOCAL_EGRESS_ID}-`

/**
 * Local egress is one pool row per VPS: `px-local` for the control plane,
 * `px-local-<nodeId>` for each cluster node. Bind capacity, probe and geo are
 * then per machine, while every local row on a host shares the same docker
 * bridge (see egressArtifactId).
 */
export function localEgressIdForNode(nodeId) {
  const key = String(nodeId || '')
    .trim()
    .replace(/[^a-zA-Z0-9_-]/g, '')
  return key ? `${LOCAL_EGRESS_NODE_PREFIX}${key}` : LOCAL_EGRESS_ID
}

export function isLocalEgressId(proxyId) {
  const id = String(proxyId || '').trim()
  return id === LOCAL_EGRESS_ID || id.startsWith(LOCAL_EGRESS_NODE_PREFIX)
}

/** Node a local row belongs to; null for the control plane (or a non-local id). */
export function localEgressNodeId(proxyId) {
  const id = String(proxyId || '').trim()
  return id.startsWith(LOCAL_EGRESS_NODE_PREFIX) ? id.slice(LOCAL_EGRESS_NODE_PREFIX.length) || null : null
}

export function isLocalEgressProxy(proxy) {
  if (!proxy || typeof proxy !== 'object') return false
  const id = String(proxy.id || '').trim()
  if (isLocalEgressId(id)) return true
  const scheme = String(proxy.scheme || proxy.kind || '')
    .trim()
    .toLowerCase()
  const host = String(proxy.host || '')
    .trim()
    .toLowerCase()
  return scheme === 'local' || host === 'local'
}

/** Remote SOCKS (url or host:port) or local egress. Empty URL is not "unbound". */
export function hasBoundExit(proxy) {
  if (isLocalEgressProxy(proxy)) return true
  if (!proxy || typeof proxy !== 'object') return false
  if (proxy.url) return true
  return !!(proxy.host && proxy.port)
}

/** Docker masquerade net for a local row. null when the row is not local egress. */
export function localEgressStatus(proxyOrId, run = docker) {
  const proxy = typeof proxyOrId === 'string' ? { id: proxyOrId } : proxyOrId
  if (!isLocalEgressProxy(proxy)) return null
  const id = String((typeof proxyOrId === 'string' ? proxyOrId : proxy?.id) || LOCAL_EGRESS_ID).trim()
  const net = inspectEgressNetwork(id || LOCAL_EGRESS_ID, run)
  if (net?.subnet) return { ok: true, mode: 'local', ...net }
  return { ok: false, reason: 'local_network_missing' }
}

export function proxyEgressReady(proxy, projectRoot, timeoutMs = 400) {
  // Direct exit. kin-egress not running is success, not egress_down.
  const blocked = proxyBlockedReason(proxy)
  if (blocked) return { ok: false, reason: blocked }
  if (isLocalEgressProxy(proxy)) return { ok: true, mode: 'direct' }
  return egressListening(projectRoot, proxy?.id, timeoutMs)
}

export function egressEnabled(_env = process.env) {
  return true
}

export function proxyKey(proxyId) {
  return String(proxyId || '')
    .trim()
    .replace(/[^a-zA-Z0-9_-]/g, '')
}

// Each host has a single local masquerade bridge, whichever per-node local row a slot holds.
function egressArtifactId(proxyId) {
  return isLocalEgressId(proxyId) ? LOCAL_EGRESS_ID : proxyId
}

export function networkName(proxyId) {
  const id = proxyKey(egressArtifactId(proxyId))
  return id ? `kin-eg-${id}` : ''
}

/** Linux iface max 15 chars. */
export function bridgeName(proxyId) {
  const hex = proxyKey(egressArtifactId(proxyId))
    .replace(/^px-/, '')
    .replace(/[^a-zA-Z0-9]/g, '')
    .slice(0, 12)
  return (`keg${hex}` || 'kegbridge').slice(0, 15)
}

export function chainName(proxyId) {
  const hex = proxyKey(egressArtifactId(proxyId))
    .replace(/^px-/, '')
    .replace(/[^a-zA-Z0-9]/g, '')
    .slice(0, 12)
  return (`KEG${hex}` || 'KEG').slice(0, 28)
}

/** 6000 slots, two ports each, 20000..31999 (below Linux default ephemeral range 32768..60999). */
const PORT_SLOTS = 6000
const PORT_BASE = 20000

function portPairAt(slot) {
  return { tcp: PORT_BASE + slot * 2, dns: PORT_BASE + slot * 2 + 1 }
}

/**
 * Deterministic port pair for an egress helper. With `taken` it probes past slots
 * already handed out; without it the result is the bare hash, which is what every
 * existing caller relies on. The unprobed form silently collides once a host runs
 * a few hundred exits — 8000 slots is a birthday-problem wall, not a safe ceiling.
 *
 * Keyed on the egress artifact id, so every local row on a host shares one pair.
 */
export function portsForProxy(proxyId, { taken, maxProbe = PORT_SLOTS } = {}) {
  const s = proxyKey(egressArtifactId(proxyId))
  let h = 2166136261
  for (let i = 0; i < s.length; i++) h = Math.imul(h ^ s.charCodeAt(i), 16777619)
  const base = (h >>> 0) % PORT_SLOTS
  if (typeof taken !== 'function') return portPairAt(base)
  const limit = Math.min(Math.max(1, maxProbe), PORT_SLOTS)
  for (let probe = 0; probe < limit; probe++) {
    const pair = portPairAt((base + probe) % PORT_SLOTS)
    if (!taken(pair)) return pair
  }
  const err = new Error(`egress_ports_exhausted: no free pair in ${PORT_SLOTS} slots from ${PORT_BASE}`)
  err.code = 'egress_ports_exhausted'
  throw err
}

/** Trailing port of a `host:port` listen spec. */
export function portFromListenSpec(spec) {
  const port = Number(
    String(spec || '')
      .trim()
      .split(':')
      .pop(),
  )
  return Number.isInteger(port) && port > 0 && port < 65536 ? port : 0
}

export function gatewayFromSubnet(subnet) {
  return gatewayOf(String(subnet || '').trim())
}

export function iptablesPlan({ chain, bridge, subnet, tcpPort, dnsPort }) {
  const tcp = String(tcpPort)
  const dns = String(dnsPort)
  // REDIRECT delivers bridge traffic to host INPUT. Allow only this proxy's
  // subnet and helper ports, ahead of host default-reject rules (e.g. Oracle).
  const inputRules = [
    [
      '-i',
      bridge,
      '-s',
      subnet,
      '-d',
      subnet,
      '-p',
      'tcp',
      '-m',
      'multiport',
      '--dports',
      `${tcp},${dns}`,
      '-j',
      'ACCEPT',
    ],
    ['-i', bridge, '-s', subnet, '-d', subnet, '-p', 'udp', '--dport', dns, '-j', 'ACCEPT'],
  ]
  return {
    add: [
      // Fail closed even while the helper starts or the NAT chain is rebuilt.
      ['-t', 'filter', '-C', 'FORWARD', '-i', bridge, '!', '-d', subnet, '-j', 'DROP'],
      ['-t', 'filter', '-I', 'FORWARD', '1', '-i', bridge, '!', '-d', subnet, '-j', 'DROP'],
      ['-t', 'nat', '-N', chain],
      ['-t', 'nat', '-C', 'PREROUTING', '-i', bridge, '-j', chain],
      ['-t', 'nat', '-A', 'PREROUTING', '-i', bridge, '-j', chain],
      ['-t', 'nat', '-F', chain],
      ['-t', 'nat', '-A', chain, '-d', subnet, '-j', 'RETURN'],
      ['-t', 'nat', '-A', chain, '-p', 'tcp', '--dport', '53', '-j', 'REDIRECT', '--to-ports', dns],
      ['-t', 'nat', '-A', chain, '-p', 'udp', '--dport', '53', '-j', 'REDIRECT', '--to-ports', dns],
      ['-t', 'nat', '-A', chain, '-p', 'tcp', '-j', 'REDIRECT', '--to-ports', tcp],
      ...inputRules.flatMap((rule) => [
        ['-t', 'filter', '-C', 'INPUT', ...rule],
        ['-t', 'filter', '-I', 'INPUT', '1', ...rule],
      ]),
    ],
    del: [
      ['-t', 'nat', '-D', 'PREROUTING', '-i', bridge, '-j', chain],
      ['-t', 'nat', '-F', chain],
      ['-t', 'nat', '-X', chain],
      ['-t', 'filter', '-D', 'FORWARD', '-i', bridge, '!', '-d', subnet, '-j', 'DROP'],
      ...inputRules.map((rule) => ['-t', 'filter', '-D', 'INPUT', ...rule]),
    ],
  }
}

/**
 * The shared-bridge variant: the same rules, once per node instead of once per
 * VM, plus isolation between the VMs now sharing the bridge.
 *
 * The per-VM plan leaves intra-subnet traffic alone — `-d subnet -j RETURN` in
 * the nat chain, and a FORWARD DROP that only fires on `! -d subnet`. On a /28
 * holding one VM and its gateway that allows nothing. On a shared /20 it would
 * let every VM on the node reach every other VM directly, and that path never
 * reaches the helper, so the route table cannot refuse it.
 *
 * The network is created with `enable_icc=false`, so Docker's own isolation
 * chain drops that traffic too. This rule is the second of the two: it lives in
 * FORWARD rather than in Docker's chains, so it still stands if those are
 * rebuilt, and it does not depend on which isolation chain a given Docker
 * version installs. Both are cheap and the failure they prevent is one VM
 * reaching another tenant's VM, so neither is relied on alone.
 *
 * It does not affect a VM reaching the internet (REDIRECT delivers that locally,
 * so it never reaches FORWARD) or the helper itself (addressed to the gateway).
 * The per-VM plan is deliberately left unchanged.
 */
export function sharedIptablesPlan({ chain, bridge, subnet, tcpPort, dnsPort }) {
  const base = iptablesPlan({ chain, bridge, subnet, tcpPort, dnsPort })
  const isolation = ['-i', bridge, '-o', bridge, '-j', 'DROP']
  return {
    add: [
      ['-t', 'filter', '-C', 'FORWARD', ...isolation],
      ['-t', 'filter', '-I', 'FORWARD', '1', ...isolation],
      ...base.add,
    ],
    del: [...base.del, ['-t', 'filter', '-D', 'FORWARD', ...isolation]],
  }
}

function commandPrefix(name) {
  const raw = String(process.env.KIN_EGRESS_CMD_PREFIX || '').trim()
  if (!raw || !['ss', 'iptables', 'ip'].includes(name)) return []
  return raw.split(/\s+/).filter(Boolean)
}

function sh(argv, { timeout = 15_000 } = {}) {
  const command = [...commandPrefix(argv[0]), ...argv]
  try {
    const out = execFileSync(command[0], command.slice(1), {
      encoding: 'utf8',
      timeout,
      stdio: ['ignore', 'pipe', 'pipe'],
    })
    return { ok: true, stdout: String(out || '').trim(), stderr: '' }
  } catch (e) {
    return {
      ok: false,
      stdout: String(e.stdout || '').trim(),
      stderr: String(e.stderr || e.message || '').trim(),
      code: e.status,
    }
  }
}

function iptables(args) {
  return sh(['iptables', ...args], { timeout: 8_000 })
}

function ipRoute(args) {
  return sh(['ip', ...args], { timeout: 8_000 })
}

function docker(args, timeout = 30_000) {
  return sh(['docker', ...args], { timeout })
}

const runFile = promisify(execFile)

/**
 * `sh` off the event loop. Same `{ ok, stdout, stderr }` contract, so anything
 * taking an injectable runner can use either. The docker CLI costs tens to
 * hundreds of milliseconds per start, and on the watchdog path that was an
 * event-loop stall per bound proxy per tick (#1495).
 */
async function shAsync(argv, { timeout = 15_000 } = {}) {
  const command = [...commandPrefix(argv[0]), ...argv]
  try {
    const { stdout } = await runFile(command[0], command.slice(1), {
      encoding: 'utf8',
      timeout,
      stdio: ['ignore', 'pipe', 'pipe'],
    })
    return { ok: true, stdout: String(stdout || '').trim(), stderr: '' }
  } catch (e) {
    return {
      ok: false,
      stdout: String(e.stdout || '').trim(),
      stderr: String(e.stderr || e.message || '').trim(),
      code: e.code,
    }
  }
}

function dockerAsync(args, timeout = 30_000) {
  return shAsync(['docker', ...args], { timeout })
}

/**
 * Explicit `--subnet` for a new egress network. Creating one without it draws from
 * the daemon's `default-address-pools`, which runs dry at a few dozen networks and
 * is why the fleet stalls around 200 VMs; an explicit subnet bypasses that pool, so
 * no dockerd restart and no disturbance to running containers.
 *
 * Keyed on the egress artifact id, so the per-node local rows that already share one
 * bridge keep sharing one subnet.
 */
function subnetCreateArgs(proxyId, run, runIp) {
  const { pool, prefix } = subnetPoolConfig()
  const taken = collectTakenSubnets({ runDocker: run, runIp })
  const subnet = createSubnetAllocator({ pool, prefix, taken }).allocate(egressArtifactId(proxyId))
  const gateway = gatewayOf(subnet)
  return ['--subnet', subnet, ...(gateway ? ['--gateway', gateway] : [])]
}

/**
 * A drained pool must surface, since falling back to the daemon pool would only
 * hide the same failure. Anything else (bad override, unreadable routes) degrades to
 * the old behaviour rather than blocking a VM from booting.
 */
function subnetArgsOrFallback(proxyId, run, runIp) {
  try {
    return { args: subnetCreateArgs(proxyId, run, runIp) }
  } catch (e) {
    if (e?.code === 'subnet_pool_exhausted') return { error: e }
    return { args: [] }
  }
}

export function egressRunDir(projectRoot, proxyId) {
  return path.join(projectRoot, 'data', 'run', 'egress', proxyKey(proxyId))
}

/** True when pid exists and is not a zombie (Linux). Used by tests and stop/reload paths. */
export function egressPidActive(pid) {
  return pidAlive(pid)
}

function pidNamespaceCommand(args) {
  const prefix = commandPrefix('ss')
  if (!prefix.length) return args
  return ['docker', 'run', '--rm', '--network', 'host', '--pid', 'host', '--privileged', 'nicolaka/netshoot', ...args]
}

function pidAlive(pid) {
  const n = Number(pid)
  if (!Number.isInteger(n) || n <= 0) return false
  const probe = pidNamespaceCommand(['sh', '-c', `kill -0 ${n} 2>/dev/null`])
  return sh(probe).ok
}

function readPid(file) {
  try {
    return Number(fs.readFileSync(file, 'utf8').trim())
  } catch {
    return 0
  }
}

function processText(pid, file) {
  const probe = pidNamespaceCommand(['sh', '-c', `cat /proc/${Number(pid)}/${file} 2>/dev/null`])
  const result = sh(probe)
  return result.ok ? result.stdout : ''
}

function listenerPid(port) {
  const probe = sh(['ss', '-H', '-ltnp', `sport = :${Number(port)}`], { timeout: 2000 })
  const match = probe.stdout.match(/pid=(\d+)/)
  return match ? Number(match[1]) : 0
}

function processExePath(pid) {
  const probe = pidNamespaceCommand(['sh', '-c', `readlink /proc/${Number(pid)}/exe 2>/dev/null`])
  const result = sh(probe)
  return result.ok ? String(result.stdout || '').trim() : ''
}

function processExeDeleted(pid) {
  return processExePath(pid).endsWith(' (deleted)')
}

function ownsEgressProcess(pid, configPath, { allowDeleted = false } = {}) {
  if (!pidAlive(pid)) return false
  // A replaced binary keeps the old inode in this process. Reusing it leaves
  // the new file unrun and its listen port permanently busy.
  if (!allowDeleted && processExeDeleted(pid)) return false
  return egressCmdlineMatches(processText(pid, 'cmdline'), configPath)
}

/** Is this NUL-separated cmdline a kin-proxy or kin-egress started with this run dir's config? */
function egressCmdlineMatches(cmdline, configPath) {
  const args = String(cmdline || '')
    .split('\0')
    .filter(Boolean)
  const configIndex = args.indexOf('-config')
  if (configIndex < 0 || !args[configIndex + 1]) return false
  const command = args.find((arg) => {
    const base = path.basename(String(arg || ''))
    return base.startsWith('kin-egress') || base.startsWith('kin-proxy')
  })
  if (!command) return false
  const argument = args[configIndex + 1]
  return (
    path.basename(argument) === path.basename(configPath) && argument.includes(path.basename(path.dirname(configPath)))
  )
}

function egressProcessPids() {
  const probe = pidNamespaceCommand([
    'sh',
    '-c',
    // One grep over every cmdline instead of a tr|grep pair per process: a host with a
    // thousand processes took seconds per scan, blocking the event loop. Relative paths
    // keep the argument list short. -s skips processes that exit mid-scan; grep then
    // exits 2, so end with true.
    'cd /proc && grep -Els "kin-egress|kin-proxy" [1-9]*/cmdline; true',
  ])
  const result = sh(probe)
  if (!result.ok) return []
  return result.stdout
    .split(/\s+/)
    .map((line) => Number(/^(\d+)\/cmdline$/.exec(line)?.[1]))
    .filter((pid) => Number.isInteger(pid) && pid > 0)
}

function staleEgressPids(configPath, exceptPid = 0) {
  const wanted = path.resolve(configPath)
  return egressProcessPids().filter(
    (pid) => pid !== exceptPid && ownsEgressProcess(pid, wanted, { allowDeleted: true }),
  )
}

/** Live kin-egress PIDs bound to one proxy config (stale pidfiles included). */
export function egressPidsForProxyConfig(projectRoot, proxyId) {
  const dir = egressRunDir(projectRoot, proxyId)
  const cfgPath = path.join(dir, 'egress.json')
  const recorded = readPid(path.join(dir, 'egress.pid'))
  const pids = new Set(staleEgressPids(cfgPath))
  if (ownsEgressProcess(recorded, cfgPath, { allowDeleted: true })) pids.add(recorded)
  return [...pids]
}

export function readEgressListenTcp(projectRoot, proxyId) {
  try {
    const cfg = JSON.parse(fs.readFileSync(path.join(egressRunDir(projectRoot, proxyId), 'egress.json'), 'utf8'))
    return String(cfg.listen_tcp || '')
  } catch {
    return ''
  }
}

/**
 * The pair a helper was actually started with. Probing means the hash is only a
 * starting point, so teardown has to read back what was written instead of
 * recomputing it — otherwise it removes iptables rows for the wrong ports.
 */
export function persistedEgressPorts(projectRoot, proxyId) {
  try {
    const cfg = JSON.parse(fs.readFileSync(path.join(egressRunDir(projectRoot, proxyId), 'egress.json'), 'utf8'))
    const tcp = portFromListenSpec(cfg?.listen_tcp)
    const dns = portFromListenSpec(cfg?.listen_dns)
    return tcp && dns ? { tcp, dns } : null
  } catch {
    return null
  }
}

/** Ports this control plane has already written for its other egress helpers. */
export function allocatedEgressPorts(projectRoot, exceptProxyId = '') {
  const used = new Set()
  const base = path.join(projectRoot || '', 'data', 'run', 'egress')
  const except = proxyKey(egressArtifactId(exceptProxyId))
  let entries = []
  try {
    entries = fs.readdirSync(base, { withFileTypes: true })
  } catch {
    return used
  }
  for (const entry of entries) {
    if (!entry.isDirectory() || entry.name === except) continue
    try {
      const cfg = JSON.parse(fs.readFileSync(path.join(base, entry.name, 'egress.json'), 'utf8'))
      for (const spec of [cfg?.listen_tcp, cfg?.listen_dns]) {
        const port = portFromListenSpec(spec)
        if (port) used.add(port)
      }
    } catch {}
  }
  return used
}

/** Keep a helper's existing pair; otherwise probe past the pairs already in use. */
export function resolveEgressPorts(projectRoot, proxyId) {
  const persisted = persistedEgressPorts(projectRoot, proxyId)
  if (persisted) return persisted
  const used = allocatedEgressPorts(projectRoot, proxyId)
  if (!used.size) return portsForProxy(proxyId)
  return portsForProxy(proxyId, { taken: (pair) => used.has(pair.tcp) || used.has(pair.dns) })
}
export function inspectEgressNetwork(proxyId, run = docker) {
  const name = networkName(proxyId)
  if (!name) return null
  const r = run(['network', 'inspect', '-f', '{{range .IPAM.Config}}{{.Subnet}}|{{.Gateway}}{{end}}', name])
  if (!r.ok) return null
  const [subnet, gateway] = String(r.stdout || '').split('|')
  return {
    name,
    network: name,
    subnet: String(subnet || '').trim(),
    gateway: String(gateway || '').trim() || gatewayFromSubnet(String(subnet || '').trim()),
    bridge: bridgeName(proxyId),
  }
}

export function ensureEgressNetwork(proxyId, run = docker, { runIp = ipRoute } = {}) {
  const name = networkName(proxyId)
  const br = bridgeName(proxyId)
  if (!name) return { ok: false, error: 'proxy_id_required' }
  const existing = inspectEgressNetwork(proxyId, run)
  if (existing?.subnet) return { ok: true, ...existing, reused: true }
  const subnet = subnetArgsOrFallback(proxyId, run, runIp)
  if (subnet.error) return { ok: false, error: subnet.error.message, code: subnet.error.code }
  const created = run([
    'network',
    'create',
    '--ipv6=false',
    ...subnet.args,
    '--opt',
    `com.docker.network.bridge.name=${br}`,
    '--opt',
    'com.docker.network.bridge.enable_ip_masquerade=false',
    '--opt',
    'com.docker.network.bridge.enable_icc=false',
    name,
  ])
  if (!created.ok && !/already exists/i.test(created.stderr || '')) {
    return { ok: false, error: created.stderr || 'docker network create failed' }
  }
  const info = inspectEgressNetwork(proxyId, run)
  if (!info?.subnet) return { ok: false, error: 'egress network missing subnet' }
  return { ok: true, ...info, reused: false }
}

/**
 * Inspect the node's one shared egress network.
 *
 * Reads the IPv4 config only: a dual-stack network emits its ranges back to
 * back, so taking the first field whole would parse as neither.
 */
export function inspectSharedEgressNetwork(nodeId, run = docker) {
  const name = sharedNetworkName(nodeId)
  const r = run(['network', 'inspect', '-f', '{{range .IPAM.Config}}{{.Subnet}}|{{.Gateway}} {{end}}', name])
  if (!r.ok) return null
  let subnet = ''
  let gateway = ''
  for (const pair of String(r.stdout || '')
    .trim()
    .split(/\s+/)) {
    const [net, gw] = pair.split('|')
    if (parseCidr(String(net || '').trim())?.prefix === undefined) continue
    subnet = String(net || '').trim()
    gateway = String(gw || '').trim()
    break
  }
  if (!subnet) return null
  return {
    name,
    network: name,
    subnet,
    gateway: gateway || gatewayFromSubnet(subnet),
    bridge: sharedBridgeName(nodeId),
    shared: true,
  }
}

/**
 * The node's one shared egress network, created on first use.
 *
 * Masquerade stays off for the same reason as a per-VM egress network: every
 * VM leaves through the helper's REDIRECT, so letting the bridge NAT would open
 * a way out that the route table never sees. `enable_icc=false` is the first of
 * the two barriers between VMs sharing this bridge; `sharedIptablesPlan` adds
 * the second.
 *
 * The /20 is allocated against live Docker and route state, like a per-VM
 * subnet, and an exhausted pool surfaces rather than silently falling back to
 * the daemon pool whose exhaustion is the reason this exists.
 */
export function ensureSharedEgressNetwork(nodeId, run = docker, { runIp = ipRoute } = {}) {
  const name = sharedNetworkName(nodeId)
  const br = sharedBridgeName(nodeId)
  const existing = inspectSharedEgressNetwork(nodeId, run)
  if (existing?.subnet) return { ok: true, ...existing, reused: true }
  let subnet = ''
  try {
    const { pool } = subnetPoolConfig()
    subnet = allocateSharedSubnet(nodeId, { pool, taken: collectTakenSubnets({ runDocker: run, runIp }) })
  } catch (e) {
    return {
      ok: false,
      error: e?.message || 'shared subnet allocation failed',
      code: e?.code || 'shared_subnet_failed',
    }
  }
  const gateway = gatewayOf(subnet)
  const created = run([
    'network',
    'create',
    '--ipv6=false',
    '--subnet',
    subnet,
    ...(gateway ? ['--gateway', gateway] : []),
    '--opt',
    `com.docker.network.bridge.name=${br}`,
    '--opt',
    'com.docker.network.bridge.enable_ip_masquerade=false',
    '--opt',
    'com.docker.network.bridge.enable_icc=false',
    name,
  ])
  if (!created.ok && !/already exists/i.test(created.stderr || '')) {
    return { ok: false, error: created.stderr || 'docker network create failed' }
  }
  const info = inspectSharedEgressNetwork(nodeId, run)
  if (!info?.subnet) return { ok: false, error: 'shared egress network missing subnet' }
  return { ok: true, ...info, reused: false }
}

/**
 * Addresses already held by endpoints on the shared network, with the
 * container that holds each.
 *
 * The owner matters: a VM's own endpoint is in this list once its container is
 * attached, so an address can only be judged "someone else's" by comparing
 * holders. Read from live state rather than a registry, so a VM removed
 * outside the control plane frees its address.
 */
export function sharedEndpointIps(nodeId, run = docker) {
  const name = sharedNetworkName(nodeId)
  const r = run([
    'network',
    'inspect',
    '-f',
    '{{range $k, $v := .Containers}}{{$v.Name}}={{$v.IPv4Address}} {{end}}',
    name,
  ])
  if (!r.ok) return { ok: false, items: [], owners: {} }
  const items = []
  const owners = {}
  for (const token of String(r.stdout || '')
    .trim()
    .split(/\s+/)) {
    const at = String(token || '').lastIndexOf('=')
    if (at <= 0) continue
    const holder = token.slice(0, at).trim()
    const ip = token
      .slice(at + 1)
      .split('/')[0]
      .trim()
    if (!ip) continue
    items.push(ip)
    owners[ip] = holder
  }
  return { ok: true, items, owners }
}

function applyIptables(plan, runIptables = iptables) {
  const checkIdx = plan.add.findIndex((a) => a.includes('-C'))
  // apply -N (ignore exists), skip -C pairs if already present, then -A/-I
  const add = plan.add
  for (let i = 0; i < add.length; i++) {
    const args = add[i]
    if (args.includes('-N')) {
      const r = runIptables(args)
      if (!r.ok && !/File exists|Chain already/i.test(r.stderr || '')) {
        /* continue; -N may fail if exists */
      }
      continue
    }
    if (args.includes('-C')) {
      const exists = runIptables(args)
      if (exists.ok) {
        i += 1
      }
      continue
    }
    const r = runIptables(args)
    if (!r.ok && !/already|exist/i.test(r.stderr || '')) {
      return { ok: false, error: r.stderr || `iptables ${args.join(' ')} failed` }
    }
  }
  void checkIdx
  return { ok: true }
}

function removeIptables(plan, runIptables = iptables) {
  for (const args of plan.del) {
    runIptables(args)
  }
  return { ok: true }
}

// Must mirror DefaultDNSUpstreams in worker/internal/egress/server.go and DEFAULT_DNS_UPSTREAMS in proxy-core.
export const DNS_UPSTREAMS = Object.freeze([
  'https://1.1.1.1/dns-query',
  'https://8.8.8.8/dns-query',
  '8.8.8.8:53',
  '1.1.1.1:53',
  'https://cloudflare-dns.com/dns-query',
  'https://dns.google/dns-query',
])
export const DNS_PRIMARY_AUTO = 'auto'

export function validDnsPrimary(value) {
  if (value === DNS_PRIMARY_AUTO || DNS_UPSTREAMS.includes(value)) return true
  // The upstream chain is comma-delimited. Reject URL forms that URL() would
  // silently normalize or that cannot be carried unchanged to kin-egress.
  if (typeof value !== 'string' || /[\s\x00-\x1f\x7f\\,#]/.test(value)) return false
  if (/%(?![a-f0-9]{2})/i.test(value)) return false
  const authority = /^https:\/\/(\[[^\]]+\]|[^/:?#]+)(?::([0-9]+))?(?:[/?]|$)/.exec(value)
  if (!authority || authority[1].includes('@')) return false
  if (authority[2] != null && (Number(authority[2]) < 1 || Number(authority[2]) > 65535)) return false
  try {
    const url = new URL(value)
    if (url.protocol !== 'https:' || !url.hostname || url.username || url.password || url.hash) return false
    // URL() validates bracketed IPv6 literals and numeric IPv4 addresses.
    if (authority[1].startsWith('[')) return true
    const host = authority[1].replace(/\.$/, '')
    return host.length <= 253 && host.split('.').every((label) => /^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$/i.test(label))
  } catch {
    return false
  }
}

// Operator picks which DNS to try first; the rest stay behind it as fallback.
// 'auto' -> '' so kin-egress uses its built-in order.
export function dnsUpstreamChain(primary) {
  if (primary === DNS_PRIMARY_AUTO || !validDnsPrimary(primary)) return ''
  return [primary, ...DNS_UPSTREAMS.filter((u) => u !== primary)].join(',')
}

export function configuredDnsUpstream() {
  if (!isDbOpen()) return ''
  try {
    return dnsUpstreamChain(new SettingsRepo(getDb()).get('proxy_pool_config')?.dns_primary)
  } catch {
    return ''
  }
}

/**
 * The DNS record types a helper answers empty, read off the proxy it serves.
 *
 * SVCB (64) and HTTPS (65) carry the alternative-service and ECH hints a
 * browser needs to pick HTTP/3 or encrypted SNI; emptying them pins traffic to
 * ordinary HTTPS without touching A/AAAA. It is a per-outlet decision, so the
 * value comes from the proxy row rather than the pool.
 *
 * Takes either shape the pool hands out — the public snapshot or the trimmed
 * `getProxyByIdWithAuth()` object — because both reach `startProxyEgress`.
 */
export function proxyDnsEmptyTypes(proxy) {
  return proxy?.dns_disable_svcb_https === true ? [64, 65] : []
}

/**
 * The pool-level default, kept for the rows added after the switch was flipped
 * and for callers with no proxy in hand. NOT the value a helper starts with:
 * `startProxyEgress` derives that from its own proxy via
 * `proxyDnsEmptyTypes()`, so a per-outlet override is not overwritten by the
 * pool on the next restart.
 */
export function configuredDnsEmptyTypes() {
  if (!isDbOpen()) return []
  return new SettingsRepo(getDb()).get('proxy_pool_config')?.dns_disable_svcb_https === true ? [64, 65] : []
}

/**
 * One shared helper serves several outlets, and kin-egress takes
 * `dns_empty_types` per helper (`Config.DNSEmptyTypes` in
 * worker/internal/egress/server.go), not per route — a `Route` is an address
 * and a proxy_url, nothing more. So a shared node cannot honour the outlets
 * separately, and the choice is which way to be wrong.
 *
 * Intersection: only block when every member wants it. A proxy showing the
 * switch off is then never blocked behind someone else's choice, which is the
 * invariant worth keeping — the other direction ("any member blocks") would
 * quietly strip HTTP/3 from outlets an operator left alone, and no amount of UI
 * can make that read correctly. The cost is that a single outlet's switch does
 * not take effect while it shares a node with one that is off; the panel says
 * so rather than leaving it to be discovered.
 *
 * Members are matched to proxies by `host:port`, not by the whole URL: that
 * pair is the pool's own uniqueness key, while the URL a member carries went
 * through a serialize/parse round trip that need not reproduce the stored
 * credentials byte for byte.
 */
export function sharedDnsEmptyTypes(members = [], blockedEndpoints = new Set()) {
  // The local side passes members (`proxyUrl`), the node side passes the route
  // table it already built (`proxy_url`). Both describe the same membership.
  const endpoints = members.map((m) => memberEndpoint(m?.proxyUrl ?? m?.proxy_url)).filter(Boolean)
  if (!endpoints.length) return []
  return endpoints.every((endpoint) => blockedEndpoints.has(endpoint)) ? [64, 65] : []
}

/** `host:port` of a member's upstream, normalized the way the pool stores it. */
export function memberEndpoint(proxyUrl) {
  const raw = String(proxyUrl || '').trim()
  if (!raw) return ''
  try {
    const url = new URL(raw)
    // URL keeps IPv6 literals bracketed in `hostname`; socksEndpoint re-adds
    // the brackets itself, so hand it the bare address.
    const host = url.hostname.replace(/^\[|\]$/g, '')
    return socksEndpoint(host, url.port || 1080)
  } catch {
    return ''
  }
}

/** The shared-helper value for this node's membership, read from the pool table. */
export function configuredSharedDnsEmptyTypes(members = []) {
  if (!isDbOpen()) return []
  try {
    const blocked = new Set()
    for (const p of new ProxiesRepo(getDb()).loadAll()) {
      if (p?.dns_disable_svcb_https !== true) continue
      const endpoint = socksEndpoint(p.host, p.port)
      if (endpoint) blocked.add(endpoint)
    }
    return sharedDnsEmptyTypes(members, blocked)
  } catch {
    return []
  }
}

/** Read stored `proxy_pool_config` from SQLite/PG settings without duplicating default numbers. */
export function configuredProxyPoolConfig() {
  if (!isDbOpen()) return null
  try {
    const cfg = new SettingsRepo(getDb()).get('proxy_pool_config')
    return cfg && typeof cfg === 'object' ? cfg : null
  } catch {
    return null
  }
}

/**
 * Matches loopback / RFC1918 / link-local forwarders (e.g. `127.0.0.1 -> sing-box`)
 * where an L4 SOCKS handshake alone does not prove upstream liveness (`tls_probe_required`).
 * Kept local to avoid a circular import with `proxy-pool.mjs`.
 */
function isLocalForwarderProxy(proxy) {
  let rawHost = proxy?.host
  const rawUrl = proxy?.url || proxy?.proxy_url
  if (!rawHost && rawUrl) {
    try {
      rawHost = new URL(String(rawUrl)).hostname
    } catch {
      return false
    }
  }
  const host = String(rawHost || '')
    .trim()
    .toLowerCase()
    .replace(/^\[|\]$/g, '')
  if (!host) return false
  if (host === 'localhost' || host === '::1' || host === '::' || host === '0.0.0.0') return true
  const v4 = host.startsWith('::ffff:') ? host.slice(7) : host
  const m = /^(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})$/.exec(v4)
  if (m) {
    const a = Number(m[1])
    const b = Number(m[2])
    if (a === 0 || a === 127 || a === 10) return true
    if (a === 172 && b >= 16 && b <= 31) return true
    if (a === 192 && b === 168) return true
    if (a === 169 && b === 254) return true
    return false
  }
  return /^f[cd][0-9a-f]{0,2}:/.test(host) || /^fe[89ab][0-9a-f]?:/.test(host)
}

/**
 * SSOT translator from normalized panel `proxy_pool_config` (13 keys) to `kin-proxy` JSON fields.
 *
 * Intentionally omits unset numeric keys instead of duplicating `DEFAULT_CONFIG`: Rust's
 * `ProbeConfig::default()` (`interval_ms=600_000`, `timeout_ms=8_000`, `enabled=false`) and
 * `FsmConfig::default()` (`cooldown_threshold=2`, `boot_grace_ms=600_000`) match `DEFAULT_CONFIG`.
 *
 * Double-probe storm guard: `probe.enabled` is always emitted as `false` unless both
 * `KIN_PROXY_INTERNAL_PROBE=1` and `poolConfig.enabled !== false`.
 *
 * Scheduling/geo-only panel keys (`disconnect_on_error`, `geo_timeout_ms`,
 * `follow_proxy_timezone`, `bind_limit`, `bind_limit_gemini`) stay in the Node control plane.
 */
export function translatePanelPoolConfig(poolConfig, { env = process.env } = {}) {
  if (!poolConfig || typeof poolConfig !== 'object') return null
  const internalProbe = String(env?.KIN_PROXY_INTERNAL_PROBE || '').trim() === '1'
  const probe = { enabled: internalProbe && poolConfig.enabled !== false }
  if (poolConfig.probe_interval_min != null) {
    const n = Number(poolConfig.probe_interval_min)
    if (Number.isFinite(n) && n > 0) probe.interval_ms = Math.round(n * 60_000)
  }
  if (poolConfig.probe_timeout_ms != null) {
    const n = Number(poolConfig.probe_timeout_ms)
    if (Number.isFinite(n) && n > 0) probe.timeout_ms = Math.round(n)
  }
  const fsm = {}
  if (poolConfig.max_failures != null) {
    const n = Number(poolConfig.max_failures)
    if (Number.isFinite(n) && n >= 1) fsm.cooldown_threshold = Math.round(n)
  }
  if (poolConfig.boot_grace_min != null) {
    const n = Number(poolConfig.boot_grace_min)
    if (Number.isFinite(n) && n >= 0) fsm.boot_grace_ms = Math.round(n * 60_000)
  }
  const dnsUpstream = poolConfig.dns_primary != null ? dnsUpstreamChain(poolConfig.dns_primary) : ''
  const defaultDnsEmptyTypes = poolConfig.dns_disable_svcb_https === true ? [64, 65] : []
  const ipv6Enabled = Object.hasOwn(poolConfig, 'ipv6_enabled') ? poolConfig.ipv6_enabled === true : undefined
  return {
    probe,
    ...(Object.keys(fsm).length ? { fsm } : {}),
    dnsUpstream,
    defaultDnsEmptyTypes,
    ipv6Enabled,
  }
}

/**
 * SSOT translator for single-proxy row metadata into `kin-proxy` top-level or per-route fields.
 * Strict manual-disable rule: only `enabled === false && last_error === null` marks
 * `manually_disabled: true` (error-disabled rows remain recoverable by health checks).
 */
export function translateProxyRowMetadata(proxy, { ipv6Enabled = undefined, entityId = '', entityKind = '' } = {}) {
  const out = {}
  if (!proxy || typeof proxy !== 'object') {
    const eid = String(entityId || '').trim()
    const ekind = String(entityKind || '').trim()
    if (eid) out.entity_id = eid
    if (ekind) out.entity_kind = ekind
    return out
  }
  const proxyId = String(proxy.id || proxy.proxy_id || '').trim()
  if (proxyId) out.proxy_id = proxyId
  if (proxy.domain_forward === true) out.domain_forward = true
  if (proxy.dns_disable_svcb_https === true) out.dns_empty_types = [64, 65]
  if (proxy.enabled === false && proxy.last_error === null) out.manually_disabled = true
  const policyBlocked =
    proxy.policy_blocked === true || (ipv6Enabled !== undefined && proxyBlockedReason(proxy, ipv6Enabled) !== null)
  if (policyBlocked) out.policy_blocked = true
  if (proxy.tls_probe_required === true || isLocalForwarderProxy(proxy)) out.tls_probe_required = true
  const tenantId = String(proxy.owner_user_id ?? proxy.tenant_id ?? '').trim()
  if (tenantId) out.tenant_id = tenantId
  const eid = String(entityId || proxy.entity_id || '').trim()
  if (eid) out.entity_id = eid
  const ekind = String(entityKind || proxy.entity_kind || '').trim()
  if (ekind) out.entity_kind = ekind
  return out
}

const AMBIGUOUS_PROXY_MATCH = Symbol('ambiguous_proxy_match')

/**
 * Normalize a proxy URL or pool row into a full credentialed identity key
 * (`scheme://user:pass@host:port`). When `collapseSocksScheme` is true (default),
 * `socks5:` and `socks5h:` normalize together so DB `socks5` rows match serialized
 * `socks5h://` route URLs; pass `false` for exact conflict checks against Rust `kin-proxy`.
 */
function canonicalProxyUrlKey(value, { collapseSocksScheme = true } = {}) {
  let raw = ''
  if (typeof value === 'string') {
    raw = value.trim()
  } else if (value && typeof value === 'object') {
    try {
      raw = value.url || value.proxy_url ? String(value.url || value.proxy_url).trim() : socksProxyUrl(value, 'socks5h')
    } catch {
      return ''
    }
  }
  if (!raw) return ''
  try {
    const u = new URL(raw)
    const proto = u.protocol.toLowerCase()
    const scheme =
      proto === 'http:'
        ? 'http'
        : proto === 'socks5:'
          ? collapseSocksScheme
            ? 'socks5h'
            : 'socks5'
          : proto === 'socks5h:'
            ? 'socks5h'
            : ''
    if (!scheme) return ''
    const host = u.hostname.replace(/^\[|\]$/g, '').toLowerCase()
    const ep = socksEndpoint(host, u.port || (scheme === 'http' ? 80 : 1080))
    if (!ep) return ''
    const decode = (s) => {
      try {
        return decodeURIComponent(s)
      } catch {
        return s
      }
    }
    const user = decode(u.username || '')
    const pass = decode(u.password || '')
    const auth = user || pass ? `${encodeURIComponent(user)}:${encodeURIComponent(pass)}@` : ''
    return `${scheme}://${auth}${ep}`
  } catch {
    return ''
  }
}

function indexUniqueProxy(map, key, row) {
  if (!key) return
  if (!map.has(key)) map.set(key, row)
  else if (map.get(key) !== row) map.set(key, AMBIGUOUS_PROXY_MATCH)
}

function uniqueProxyHit(map, key) {
  if (!key) return null
  const hit = map.get(key)
  return hit && hit !== AMBIGUOUS_PROXY_MATCH ? hit : null
}

function proxyRowMatchesUrlKey(row, targetUrlKey) {
  if (!row || !targetUrlKey) return false
  const rowKey = canonicalProxyUrlKey(row)
  return Boolean(rowKey && rowKey === targetUrlKey)
}

/**
 * Enrich or strip shared-mode `routes` according to the active engine:
 * - `go`: strictly emits bare `{ vm_ip, proxy_url }` (Go `kin-egress` has no per-route
 *   `domain_forward` or `dns_empty_types` and requires top-level intersection).
 * - `rust`: attaches independent per-route `proxy_id`, `domain_forward`, `dns_empty_types`,
 *   `manually_disabled`, `policy_blocked`, `tls_probe_required`, `tenant_id`, `entity_id`,
 *   `entity_kind` so outlets sharing a bridge (or even sharing one `exit_id`) stay isolated.
 *
 * Matching order strictly prevents shared `host:port` sticky-session residential proxies
 * (same gateway host:port, distinct `username:password`) from collapsing onto one `proxy_id`
 * and triggering `conflicting proxy_url for duplicate proxy_id` in `kin-proxy`:
 *   1. Explicit `member.proxy` (when its URL matches `r.proxy_url` or carries no URL).
 *   2. `member.proxyId` / `r.proxy_id` looked up in `byId` (only when full URL matches).
 *   3. Unique full credentialed URL match (`scheme://user:pass@host:port`).
 *   4. Unique `host:port` fallback (strictly skipped when >1 proxy row shares that endpoint).
 *   5. Final guard: strips any `proxy_id` mapped to >1 distinct `proxy_url` across `routes`.
 */
export function enrichSharedRoutesForEngine(
  routes = [],
  { engine = 'rust', proxies = null, poolConfig = null, members = [], topDnsEmptyTypes = [] } = {},
) {
  if (engine === 'go') {
    return routes.map((r) => ({ vm_ip: String(r.vm_ip), proxy_url: String(r.proxy_url) }))
  }
  let proxyRows = Array.isArray(proxies) ? proxies : null
  if (!proxyRows && isDbOpen()) {
    try {
      proxyRows = new ProxiesRepo(getDb()).loadAll()
    } catch {
      proxyRows = []
    }
  }
  const byFullUrl = new Map()
  const byEndpoint = new Map()
  const byId = new Map()
  for (const p of proxyRows || []) {
    if (!p || typeof p !== 'object') continue
    if (p.id) byId.set(String(p.id), p)
    indexUniqueProxy(byFullUrl, canonicalProxyUrlKey(p), p)
    const ep = p.host && p.port ? socksEndpoint(p.host, p.port) : memberEndpoint(p.url || p.proxy_url)
    indexUniqueProxy(byEndpoint, ep, p)
  }
  const memberByIp = new Map()
  for (const m of members || []) {
    const ip = String(m?.ip || m?.vm_ip || '').trim()
    if (ip) memberByIp.set(ip, m)
  }
  const ipv6Enabled =
    poolConfig && typeof poolConfig === 'object' && Object.hasOwn(poolConfig, 'ipv6_enabled')
      ? poolConfig.ipv6_enabled === true
      : undefined
  const hasTopEmpty = Array.isArray(topDnsEmptyTypes) && topDnsEmptyTypes.length > 0

  const matchById = (id, urlKey) => {
    if (!id) return null
    const candidate = byId.get(String(id))
    return proxyRowMatchesUrlKey(candidate, urlKey) ? candidate : null
  }

  const enriched = routes.map((r) => {
    const vmIp = String(r.vm_ip)
    const proxyUrl = String(r.proxy_url)
    const member = memberByIp.get(vmIp)
    const urlKey = canonicalProxyUrlKey(proxyUrl)
    const ep = memberEndpoint(proxyUrl)
    const inlineProxy =
      member?.proxy &&
      typeof member.proxy === 'object' &&
      (!canonicalProxyUrlKey(member.proxy) || proxyRowMatchesUrlKey(member.proxy, urlKey))
        ? member.proxy
        : null
    const row =
      inlineProxy ||
      matchById(member?.proxyId, urlKey) ||
      matchById(r.proxy_id, urlKey) ||
      uniqueProxyHit(byFullUrl, urlKey) ||
      uniqueProxyHit(byEndpoint, ep) ||
      null
    const meta = translateProxyRowMetadata(row || { url: proxyUrl }, {
      ipv6Enabled,
      entityId: member?.entityId || member?.vmId || r.entity_id || '',
      entityKind: member?.entityKind || r.entity_kind || (member?.vmId ? 'vm' : ''),
    })
    const out = { vm_ip: vmIp, proxy_url: proxyUrl }
    if (meta.proxy_id) out.proxy_id = meta.proxy_id
    if (r.domain_forward !== undefined) out.domain_forward = r.domain_forward === true
    else if (meta.domain_forward === true) out.domain_forward = true
    if (Array.isArray(r.dns_empty_types)) out.dns_empty_types = r.dns_empty_types
    else if (meta.dns_empty_types) out.dns_empty_types = meta.dns_empty_types
    else if (row && hasTopEmpty) out.dns_empty_types = []
    if (meta.manually_disabled === true || r.manually_disabled === true) out.manually_disabled = true
    if (meta.policy_blocked === true || r.policy_blocked === true) out.policy_blocked = true
    if (meta.tls_probe_required === true || r.tls_probe_required === true) out.tls_probe_required = true
    if (meta.tenant_id) out.tenant_id = meta.tenant_id
    if (meta.entity_id) out.entity_id = meta.entity_id
    if (meta.entity_kind) out.entity_kind = meta.entity_kind
    return out
  })

  // Defense-in-depth: never emit two distinct `proxy_url`s under the same `proxy_id`
  // (Rust `kin-proxy` rejects the whole route table fail-closed on conflicting proxy_id).
  const urlsByProxyId = new Map()
  for (const item of enriched) {
    if (!item.proxy_id) continue
    const exactKey = canonicalProxyUrlKey(item.proxy_url, { collapseSocksScheme: false }) || item.proxy_url.trim()
    let set = urlsByProxyId.get(item.proxy_id)
    if (!set) {
      set = new Set()
      urlsByProxyId.set(item.proxy_id, set)
    }
    set.add(exactKey)
  }
  for (const item of enriched) {
    if (item.proxy_id && (urlsByProxyId.get(item.proxy_id)?.size || 0) > 1) {
      delete item.proxy_id
    }
  }
  return enriched
}

const EGRESS_POLL_MS = 50
const egressWaitLock = new Int32Array(new SharedArrayBuffer(4))

function sleepMsSync(ms) {
  if (!Number.isFinite(ms) || ms <= 0) return
  Atomics.wait(egressWaitLock, 0, 0, Math.min(Math.floor(ms), 2_147_483_647))
}

const delay = (ms) => new Promise((resolve) => setTimeout(resolve, ms))

const DOCKER_SOCK = '/var/run/docker.sock'
const EGRESS_CONTAINER_CFG_DIR = '/etc/kin-egress'
const EGRESS_CONTAINER_BIN_DIR = '/opt/kin-egress-bin'

/**
 * Where a control-plane kin-egress runs.
 *
 * `process`: a detached child of this Node process. Inside the vm2api container
 * that child still lives in the container's cgroup, so every `docker restart
 * vm2api` (deploy, upgrade, crash) killed every helper. Each SOCKS slot then had
 * no DNS and no TCP until a probe or the watchdog respawned it, and requests on
 * those slots failed with EAI_AGAIN.
 *
 * `container`: each helper is its own host-network container with a restart
 * policy, so it outlives control-plane restarts and the existing reuse path
 * keeps it. Chosen automatically when the control plane runs in Docker (the
 * compose file sets VM2API_CONTAINER_NAME and mounts the socket);
 * KIN_EGRESS_RUNTIME=process|container overrides.
 */
export function egressRuntime(env = process.env, sockExists = () => fs.existsSync(DOCKER_SOCK)) {
  const forced = String(env?.KIN_EGRESS_RUNTIME || '')
    .trim()
    .toLowerCase()
  if (forced === 'container' || forced === 'process') return forced
  return String(env?.VM2API_CONTAINER_NAME || '').trim() && sockExists() ? 'container' : 'process'
}

/** Control-plane helper container; `kin-egress-<key>` is taken by pre-1.3.88 node helpers. */
export function egressContainerName(proxyId) {
  return `kin-cp-egress-${proxyKey(proxyId)}`
}

/**
 * docker run argv for one helper. The digest covers everything that needs a new
 * container: config body, mounts and the binary on disk (an upgrade swaps it).
 * The image only supplies a root filesystem for the static binary, so it stays
 * out of the digest: a control-plane image bump must not cut every slot's exit.
 * `platform` pins the native image: the ARM64 control plane exports
 * DOCKER_DEFAULT_PLATFORM=linux/amd64 for slots, which `docker run` would inherit.
 */
export function egressContainerSpec({
  proxyId,
  body,
  hostDir,
  hostBinDir,
  binName,
  image,
  binFingerprint = '',
  platform = nativeDockerPlatform(),
}) {
  const name = egressContainerName(proxyId)
  // Proxy URL, DNS and policy reload via SIGHUP; only fields that need a new
  // container are hashed. The container name already pins proxy_id.
  const digest = crypto
    .createHash('sha256')
    .update(['egress-v2', egressRebuildKey(body), hostDir, hostBinDir, binName, binFingerprint].map(String).join('\0'))
    .digest('hex')
    .slice(0, 16)
  const args = [
    'run',
    '-d',
    '--name',
    name,
    '--network',
    'host',
    '--restart',
    'unless-stopped',
    '--read-only',
    '--cap-drop',
    'ALL',
    '--security-opt',
    'no-new-privileges',
    // Same uid as the control plane that wrote the 0600 config; no capabilities.
    '--user',
    '0:0',
    '--log-driver',
    'local',
    '--log-opt',
    'max-size=10m',
    // Each spliced connection holds two descriptors, and a shared helper holds
    // them for every VM on the node rather than for one. The daemon default
    // (often 1024 soft) is ample for a per-VM helper and the first thing a
    // shared one hits.
    //
    // Fixed, not derived from how many VMs there are: this is a container
    // argument, so a limit that tracked membership would force a new container
    // every time a VM joined — exactly the rebuild the SIGHUP reload avoids. A
    // descriptor table grows lazily, so an unused ceiling costs nothing.
    '--ulimit',
    `nofile=${EGRESS_NOFILE}:${EGRESS_NOFILE}`,
    '--label',
    'kin.egress=1',
    '--label',
    'kin.egress.local=1',
    '--label',
    `kin.egress.proxy=${proxyId}`,
    '--label',
    `kin.egress.cfg=${digest}`,
    '--label',
    `kin.egress.bin=${binFingerprint}`,
    '--label',
    'kin.egress.reload=hup',
    ...(platform ? ['--platform', platform] : []),
    '-v',
    `${hostDir}:${EGRESS_CONTAINER_CFG_DIR}:ro`,
    '-v',
    `${hostBinDir}:${EGRESS_CONTAINER_BIN_DIR}:ro`,
    '--entrypoint',
    `${EGRESS_CONTAINER_BIN_DIR}/${binName}`,
    image,
    '-config',
    `${EGRESS_CONTAINER_CFG_DIR}/egress.json`,
  ]
  return { name, digest, args }
}

/** Config fields that a running helper cannot take by SIGHUP. */
export function egressRebuildKey(body) {
  try {
    const cfg = typeof body === 'string' ? JSON.parse(body) : body
    return [cfg?.proxy_id || '', cfg?.listen_tcp || '', cfg?.listen_dns || ''].join('\0')
  } catch {
    return String(body)
  }
}

/** Atomically replace a 0600 config file. */
function writeConfigAtomic(file, body) {
  const tmp = `${file}.${process.pid}.${crypto.randomBytes(4).toString('hex')}.tmp`
  fs.writeFileSync(tmp, body, { mode: 0o600 })
  fs.renameSync(tmp, file)
}

/** Docker platform of this control plane; the helper image and binary are native to it. */
export function nativeDockerPlatform(arch = process.arch) {
  const name = { x64: 'amd64', arm64: 'arm64' }[arch]
  return name ? `linux/${name}` : ''
}

const binFingerprintCache = new Map()

/**
 * Content hash of the helper binary. The entrypoint re-copies bin/ on every start,
 * so size and mtime change on a plain restart; only the bytes mean an upgrade.
 * Cached per stat so the per-probe inspect path hashes once per binary swap.
 */
export function egressBinFingerprint(bin) {
  let st
  try {
    st = fs.statSync(bin)
  } catch {
    return ''
  }
  const key = `${st.dev}:${st.ino}:${st.size}:${st.mtimeMs}`
  const cached = binFingerprintCache.get(bin)
  if (cached?.key === key) return cached.value
  let value
  try {
    value = crypto.createHash('sha256').update(fs.readFileSync(bin)).digest('hex').slice(0, 16)
  } catch {
    return ''
  }
  binFingerprintCache.set(bin, { key, value })
  return value
}

/** null when the container does not exist. */
const EGRESS_INSPECT_FORMAT =
  '{{.State.Running}}|{{.State.Restarting}}|{{.State.Pid}}|{{index .Config.Labels "kin.egress.cfg"}}|{{index .Config.Labels "kin.egress.bin"}}|{{index .Config.Labels "kin.egress.reload"}}'

/** One parse for both runners, so the sync and async probes cannot disagree. */
function parseEgressInspect(name, r) {
  if (!r.ok) {
    if (/no such (?:object|container)/i.test(r.stderr || '')) return null
    return { name, error: 'egress_container_inspect_unavailable' }
  }
  const [running, restarting, pid, digest, bin, reload] = String(r.stdout || '')
    .trim()
    .split('|')
  return {
    name,
    running: running === 'true',
    restarting: restarting === 'true',
    pid: Number(pid) || 0,
    digest: String(digest || '').trim(),
    bin: String(bin || '').trim(),
    reload: String(reload || '').trim(),
  }
}

export function inspectEgressContainer(name, runDocker = docker) {
  return parseEgressInspect(name, runDocker(['inspect', '-f', EGRESS_INSPECT_FORMAT, name]))
}

export async function inspectEgressContainerAsync(name, runDocker = dockerAsync) {
  return parseEgressInspect(name, await runDocker(['inspect', '-f', EGRESS_INSPECT_FORMAT, name]))
}

/**
 * The process runtime cannot see a helper container's PID (separate PID namespace on the host network),
 * so a `kin-cp-egress-*` left by the container runtime would hold the ports with an old config. Remove it
 * first; no docker CLI/socket means no such container.
 */
function removeLeftoverEgressContainer(proxyId, runDocker) {
  const name = egressContainerName(proxyId)
  const existing = inspectEgressContainer(name, runDocker)
  // Process mode also runs without Docker; it must still verify the port before taking it.
  if (!existing || existing.error) return { ok: true, removed: false }
  const removed = runDocker(['rm', '-f', name])
  if (!removed.ok && !/no such container/i.test(removed.stderr || '')) {
    return { ok: false, error: `egress_container_remove_failed: ${removed.stderr || 'docker rm failed'}` }
  }
  return { ok: true, removed: true }
}

/** A crash loop reports Running too; only a settled helper counts. */
function egressContainerHealthy(info) {
  return !!(info?.running && !info.restarting)
}

let selfImageCache = ''

function selfImage(runDocker, env = process.env) {
  if (selfImageCache) return selfImageCache
  const name = String(env?.VM2API_CONTAINER_NAME || '').trim() || 'vm2api'
  const r = runDocker(['inspect', '-f', '{{.Image}}', name])
  if (r.ok && r.stdout) selfImageCache = String(r.stdout).trim()
  return selfImageCache
}

async function startEgressContainer({
  projectRoot,
  proxyId,
  cfg,
  tcpPort,
  dnsPort,
  listenHost,
  bin,
  runDocker,
  hostPath,
  image,
}) {
  const dir = egressRunDir(projectRoot, proxyId)
  const cfgPath = path.join(dir, 'egress.json')
  const binFingerprint = egressBinFingerprint(bin)
  if (!binFingerprint) return { ok: false, error: `${path.basename(bin) || 'kin-proxy'} binary not found: ${bin}` }
  const imageRef = image || selfImage(runDocker)
  if (!imageRef) return { ok: false, error: 'egress_image_unknown' }
  const body = `${JSON.stringify(cfg, null, 2)}\n`
  const spec = egressContainerSpec({
    proxyId,
    body,
    hostDir: hostPath(dir),
    hostBinDir: hostPath(path.dirname(bin)),
    binName: path.basename(bin),
    image: imageRef,
    binFingerprint,
  })
  const done = (reused, reloaded = false) => ({
    ok: true,
    pid: 0,
    reused,
    reloaded,
    configPath: cfgPath,
    container: spec.name,
    listen_tcp: cfg.listen_tcp,
  })
  const existing = inspectEgressContainer(spec.name, runDocker)
  if (existing?.error) return { ok: false, error: existing.error }
  if (
    egressContainerHealthy(existing) &&
    existing.digest === spec.digest &&
    existing.reload === 'hup' &&
    fs.existsSync(cfgPath)
  ) {
    if (fs.readFileSync(cfgPath, 'utf8') === body) return done(true)
    // Proxy/DNS/policy change: keep the container and its established connections.
    writeConfigAtomic(cfgPath, body)
    const hup = runDocker(['kill', '--signal', 'HUP', spec.name])
    if (hup.ok) return done(true, true)
    // Fall through and rebuild if the signal could not be delivered.
  }
  // Blue/green overlap: the draining controller still streams through this helper. Keep the
  // running container and rebuild it once that controller has exited.
  if (egressContainerHealthy(existing) && isOverlap()) {
    const args = { projectRoot, proxyId, cfg, tcpPort, dnsPort, listenHost, bin, runDocker, hostPath, image }
    deferUntilExclusive(`egress:${proxyId}`, () => startEgressContainer(args))
    return { ...done(true), deferred: true }
  }
  // A helper spawned by an older control plane (process runtime) still holds the ports.
  for (const pid of egressPidsForProxyConfig(projectRoot, proxyId)) {
    const stopped = await stopOwnedEgress(pid)
    if (!stopped.ok) return { ok: false, error: stopped.error, pid }
  }
  fs.rmSync(path.join(dir, 'egress.pid'), { force: true })
  if (existing) {
    const removed = runDocker(['rm', '-f', spec.name])
    if (!removed.ok && !/no such container/i.test(removed.stderr || '')) {
      return { ok: false, error: `egress_container_remove_failed: ${removed.stderr || 'docker rm failed'}` }
    }
  }
  for (const port of [tcpPort, dnsPort]) {
    if (!(port > 0)) continue
    const free = await waitPortReleased(listenHost, port)
    if (!free.ok) return { ok: false, error: free.error, port }
  }
  fs.writeFileSync(cfgPath, body, { mode: 0o600 })
  const created = runDocker(spec.args, 60_000)
  if (!created.ok) return { ok: false, error: `egress_container_failed: ${created.stderr || 'docker run failed'}` }
  // Readiness is the caller's waitListen; this process cannot see the helper's PID, so none is returned.
  return done(false)
}

/**
 * The helper's on-disk config.
 *
 * One construction point on purpose: the container path, the SIGHUP path and
 * the spawn path all have to agree, and a field added to only some of them
 * becomes a setting that survives a restart but not a reload, or the reverse.
 * `routes` is the field that makes this load-bearing — a shared helper's
 * membership changes far more often than anything else here.
 */
export function egressConfigFor({
  proxyId,
  proxyUrl = '',
  listenTcp,
  listenDns,
  dnsUpstream = undefined,
  dnsEmptyTypes = [],
  domainForward = false,
  routes = [],
  poolConfig = null,
  proxy = null,
  engine = 'rust',
  env = process.env,
}) {
  const isGo = engine === 'go'
  const translated = !isGo ? translatePanelPoolConfig(poolConfig, { env }) : null
  const effDnsUpstream = dnsUpstream !== undefined ? dnsUpstream : translated?.dnsUpstream || ''
  const cfg = { proxy_id: proxyId, proxy_url: proxyUrl, listen_tcp: listenTcp, listen_dns: listenDns }
  if (effDnsUpstream) cfg.dns_upstream = effDnsUpstream
  if (dnsEmptyTypes.length) cfg.dns_empty_types = dnsEmptyTypes
  // Go `kin-egress` strictly forbids combining shared `routes` with `domain_forward`.
  if (domainForward && !(isGo && routes.length)) cfg.domain_forward = true
  if (!isGo && proxy && typeof proxy === 'object' && !routes.length) {
    const meta = translateProxyRowMetadata(proxy, { ipv6Enabled: translated?.ipv6Enabled })
    if (meta.tls_probe_required) cfg.tls_probe_required = true
    if (meta.manually_disabled) cfg.manually_disabled = true
    if (meta.policy_blocked) cfg.policy_blocked = true
    if (meta.tenant_id) cfg.tenant_id = meta.tenant_id
  }
  if (translated) {
    if (translated.fsm) cfg.fsm = translated.fsm
    if (translated.probe) cfg.probe = translated.probe
  }
  // Omitted when empty, so a per-VM helper's config is byte-identical to what
  // an older control plane wrote and does not look like a change to reload.
  if (routes.length) {
    cfg.routes = isGo ? routes.map((r) => ({ vm_ip: String(r.vm_ip), proxy_url: String(r.proxy_url) })) : routes
  }
  return cfg
}

export function egressConfigBody(cfg) {
  return JSON.stringify(cfg, null, 2) + '\n'
}

export async function startEgressProcess({
  projectRoot,
  proxyId,
  proxyUrl,
  tcpPort,
  dnsPort,
  listenHost,
  bin,
  engine,
  dnsUpstream = '',
  dnsEmptyTypes = [],
  domainForward = false,
  routes = [],
  poolConfig = null,
  proxy = null,
  runtime = egressRuntime(),
  runDocker = docker,
  hostPath = (p) => toHostPath(p, { projectRoot }),
  image = '',
}) {
  const resolvedBin =
    bin !== undefined
      ? { ok: true, bin, engine: engine || (isRustEgressBin(bin) ? 'rust' : 'go') }
      : resolveEgressBin({ projectRoot })
  if (!resolvedBin.ok) return { ok: false, error: resolvedBin.error, code: resolvedBin.code }
  const effectiveBin = resolvedBin.bin
  const effectiveEngine = engine || resolvedBin.engine
  const blocked = proxyBlockedReason({ url: proxyUrl })
  if (blocked) return { ok: false, error: blocked }
  if (!listenHost) return { ok: false, error: 'egress listen host required' }
  const dir = egressRunDir(projectRoot, proxyId)
  fs.mkdirSync(dir, { recursive: true, mode: 0o700 })
  const pidFile = path.join(dir, 'egress.pid')
  const cfgPath = path.join(dir, 'egress.json')
  // Fingerprint of the binary the running helper was started from; only a
  // helper started by this version (which handles SIGHUP) writes it.
  const binFpFile = path.join(dir, 'egress.binfp')
  const listenTcp = `${listenHost}:${tcpPort}`
  const listenDns = `${listenHost}:${dnsPort}`
  if (runtime === 'container') {
    const cfg = egressConfigFor({
      proxyId,
      proxyUrl,
      listenTcp,
      listenDns,
      dnsUpstream,
      dnsEmptyTypes,
      domainForward,
      routes,
      poolConfig,
      proxy,
      engine: effectiveEngine,
    })
    return startEgressContainer({
      projectRoot,
      proxyId,
      cfg,
      tcpPort,
      dnsPort,
      listenHost,
      bin: effectiveBin,
      runDocker,
      hostPath,
      image,
    })
  }
  const wanted = egressConfigFor({
    proxyId,
    proxyUrl,
    listenTcp,
    listenDns,
    dnsUpstream,
    dnsEmptyTypes,
    domainForward,
    routes,
    poolConfig,
    proxy,
    engine: effectiveEngine,
  })
  const wantedBody = egressConfigBody(wanted)
  const existing = readPid(pidFile)
  const configMatches = ownsEgressProcess(existing, cfgPath)
  if (configMatches) {
    try {
      const old = JSON.parse(fs.readFileSync(cfgPath, 'utf8'))
      // Compare binary fingerprint BEFORE reusing: switching engines (`kin-proxy` <-> `kin-egress`)
      // or upgrading the binary with byte-identical `egress.json` must restart onto the target binary.
      const binFp = egressBinFingerprint(effectiveBin)
      let runningFp = ''
      try {
        runningFp = fs.readFileSync(binFpFile, 'utf8').trim()
      } catch {}
      const fpMatches = Boolean(binFp && runningFp === binFp)
      // Legacy pre-binfp helpers (no `egress.binfp` on disk) may be reused when config is
      // unchanged ONLY if `/proc/<pid>/exe` resolves to the exact same binary bytes; never
      // SIGHUP them because an un-fingerprinted binary may predate SIGHUP support.
      const runningExe = !runningFp && binFp ? processExePath(existing) : ''
      const legacyExeMatches = Boolean(
        runningExe && !runningExe.endsWith(' (deleted)') && egressBinFingerprint(runningExe) === binFp,
      )
      const sameBinary = fpMatches || legacyExeMatches
      const noStale = staleEgressPids(cfgPath, existing).length === 0
      if (sameBinary && egressConfigBody(old) === wantedBody && noStale) {
        return { ok: true, pid: existing, reused: true, configPath: cfgPath }
      }
      // Same listeners and a reload-capable binary: swap proxy/DNS/policy by SIGHUP.
      if (fpMatches && old.listen_tcp === listenTcp && old.listen_dns === listenDns && noStale) {
        writeConfigAtomic(cfgPath, wantedBody)
        process.kill(existing, 'SIGHUP')
        return { ok: true, pid: existing, reused: true, reloaded: true, configPath: cfgPath }
      }
    } catch {}
  }
  const leftover = removeLeftoverEgressContainer(proxyId, runDocker)
  if (!leftover.ok) return { ok: false, error: leftover.error }
  const portOwner = listenerPid(tcpPort)
  if (portOwner && !ownsEgressProcess(portOwner, cfgPath, { allowDeleted: true })) {
    return { ok: false, error: 'egress_port_busy', pid: portOwner }
  }
  const superseded = [
    ...new Set([...(configMatches ? [existing] : []), ...staleEgressPids(cfgPath), portOwner].filter(Boolean)),
  ]
  for (const pid of superseded) {
    const stopped = await stopOwnedEgress(pid)
    if (!stopped.ok) return { ok: false, error: stopped.error, pid }
  }
  if (tcpPort > 0) {
    const portFree = await waitPortReleased(listenHost, tcpPort)
    if (!portFree.ok) return { ok: false, error: portFree.error, pid: superseded[0] || existing }
  }
  if (dnsPort > 0) {
    const dnsFree = await waitPortReleased(listenHost, dnsPort)
    if (!dnsFree.ok) return { ok: false, error: dnsFree.error, pid: superseded[0] || existing }
  }
  if (!fs.existsSync(effectiveBin)) {
    return { ok: false, error: `${path.basename(effectiveBin) || 'kin-proxy'} binary not found: ${effectiveBin}` }
  }
  fs.writeFileSync(cfgPath, wantedBody, { mode: 0o600 })
  const spawned = await spawnDetachedEgress(effectiveBin, cfgPath)
  if (!spawned.ok) return spawned
  // Port 0 is ephemeral: no fixed port to resolve a listener from, so the spawned helper is the owner.
  const realPid = tcpPort > 0 ? await waitForListenerPid(listenHost, tcpPort) : spawned.pid
  if (!realPid) return { ok: false, error: `${path.basename(effectiveBin) || 'kin-proxy'} ${listenTcp} did not listen` }
  fs.writeFileSync(pidFile, String(realPid) + '\n', { mode: 0o600 })
  fs.writeFileSync(binFpFile, egressBinFingerprint(effectiveBin) + '\n', { mode: 0o600 })
  return { ok: true, pid: realPid, reused: false, configPath: cfgPath, listen_tcp: listenTcp, engine: effectiveEngine }
}

export function stopEgressProcess(projectRoot, proxyId, { runtime = egressRuntime(), runDocker = docker } = {}) {
  const dir = egressRunDir(projectRoot, proxyId)
  const pidFile = path.join(dir, 'egress.pid')
  const cfgPath = path.join(dir, 'egress.json')
  if (runtime === 'container') {
    const removed = runDocker(['rm', '-f', egressContainerName(proxyId)])
    if (!removed.ok && !/no such container/i.test(removed.stderr || ''))
      return { ok: false, error: 'egress_stop_failed' }
    // Fall through: a process-runtime helper from an older control plane may still run.
  } else {
    const leftover = removeLeftoverEgressContainer(proxyId, runDocker)
    if (!leftover.ok) return { ok: false, error: 'egress_stop_failed' }
  }
  const pids = [...new Set(egressPidsForProxyConfig(projectRoot, proxyId))]
  const pending = []
  for (const pid of pids) {
    const signaled = sh(pidNamespaceCommand(['sh', '-c', `kill -TERM ${Number(pid)} 2>/dev/null`]))
    if (!signaled.ok && pidAlive(pid)) return { ok: false, error: 'egress_stop_failed' }
    if (ownsEgressProcess(pid, cfgPath, { allowDeleted: true })) pending.push(pid)
  }
  if (pending.length) return { ok: true, pending }
  try {
    fs.rmSync(pidFile, { force: true })
  } catch (error) {
    return { ok: false, error: `egress_pid_cleanup_failed: ${error.code || error.message}` }
  }
  return { ok: true, pending }
}

async function stopOwnedEgress(pid) {
  const signaled = sh(pidNamespaceCommand(['sh', '-c', `kill -TERM ${Number(pid)} 2>/dev/null`]))
  if (!signaled.ok && pidAlive(pid)) return { ok: false, error: 'egress_stop_failed' }
  return waitEgressExit(pid)
}

/** One verdict for both probes, given container info either runner fetched. */
function egressContainerVerdict(projectRoot, proxyId, container, info, bin) {
  if (info?.error) return { ok: false, pending: true, reason: info.error, container }
  if (!egressContainerHealthy(info)) return { ok: false, pid: info?.pid || null, reason: 'not_running', container }
  // A surviving helper keeps executing the replaced inode; report it down so probe and watchdog repair it,
  // as the process runtime does for a deleted executable.
  const current = egressBinFingerprint(bin)
  if (info.bin && current && info.bin !== current)
    return { ok: false, pid: info.pid, reason: 'stale_binary', container }
  return { ok: true, pid: info.pid, listen_tcp: readEgressListenTcp(projectRoot, proxyId), container }
}

/**
 * Liveness of a slot's kin-egress, off the event loop.
 *
 * Same verdict as `inspectEgressProcess`; only the container probe differs, and
 * both share `egressContainerVerdict` so the two cannot drift. Callers already
 * inside an async function should prefer this: the sync probe shells out to the
 * docker CLI, which stalled the loop once per bound proxy per watchdog tick and
 * pushed direct-link dials past their deadline (#1495).
 */
export async function inspectEgressProcessAsync(
  projectRoot,
  proxyId,
  { runtime = egressRuntime(), runDocker = dockerAsync, bin = egressBinFor(projectRoot) } = {},
) {
  if (runtime !== 'container') return inspectEgressProcess(projectRoot, proxyId, { runtime, bin })
  const container = egressContainerName(proxyId)
  return egressContainerVerdict(
    projectRoot,
    proxyId,
    container,
    await inspectEgressContainerAsync(container, runDocker),
    bin,
  )
}

export function inspectEgressProcess(
  projectRoot,
  proxyId,
  { runtime = egressRuntime(), runDocker = docker, bin = egressBinFor(projectRoot) } = {},
) {
  if (runtime === 'container') {
    const container = egressContainerName(proxyId)
    return egressContainerVerdict(projectRoot, proxyId, container, inspectEgressContainer(container, runDocker), bin)
  }
  const dir = egressRunDir(projectRoot, proxyId)
  const pid = readPid(path.join(dir, 'egress.pid'))
  if (!ownsEgressProcess(pid, path.join(dir, 'egress.json'))) {
    return { ok: false, pid: pid || null, reason: 'not_running' }
  }
  let listenTcp = ''
  try {
    listenTcp = String(JSON.parse(fs.readFileSync(path.join(dir, 'egress.json'), 'utf8')).listen_tcp || '')
  } catch {
    listenTcp = ''
  }
  return { ok: true, pid, listen_tcp: listenTcp }
}

export function egressListening(projectRoot, proxyId, timeoutMs = 400) {
  if (isLocalEgressProxy(typeof proxyId === 'object' ? proxyId : { id: proxyId })) {
    return { ok: true, mode: 'direct' }
  }
  const st = inspectEgressProcess(projectRoot, proxyId)
  if (!st.ok) return st
  const spec = String(st.listen_tcp || '')
  const colon = spec.lastIndexOf(':')
  const host = colon > 0 ? spec.slice(0, colon) : ''
  const port = colon > 0 ? Number(spec.slice(colon + 1)) : 0
  if (!host || !Number.isFinite(port) || port <= 0) return { ok: false, pid: st.pid, reason: 'bad_listen' }
  const listening = waitListen(host, port, timeoutMs, st.container ? 0 : st.pid)
  if (listening == null) return { ok: false, pending: true, pid: st.pid, reason: 'egress_listener_probe_unavailable' }
  if (!listening) return { ok: false, pid: st.pid, reason: 'not_listening' }
  return st
}

/**
 * `egressListening` without event-loop stalls, for the proxy probe path. The sync version starts
 * four child processes per bound proxy (`kill -0`, `readlink`, `cat cmdline`, `ss -ltnp`; ~50-65 ms on the production
 * host) on the control plane's only thread, and every probe round ran it for each bound proxy while other proxies'
 * latency was being timed. Here the process checks read /proc directly (same pid namespace as this process) and
 * `ss` runs asynchronously. With KIN_EGRESS_CMD_PREFIX (helpers in another pid namespace) the sync path is kept.
 */
export async function egressListeningAsync(
  projectRoot,
  proxyId,
  timeoutMs = 400,
  { runtime = egressRuntime(), procRoot = '/proc', run = shAsync, alive = processAlive } = {},
) {
  if (isLocalEgressProxy(typeof proxyId === 'object' ? proxyId : { id: proxyId })) {
    return { ok: true, mode: 'direct' }
  }
  if (commandPrefix('ss').length) return egressListening(projectRoot, proxyId, timeoutMs)
  const st =
    runtime === 'container'
      ? await inspectEgressProcessAsync(projectRoot, proxyId, { runtime })
      : inspectEgressProcessProcfs(projectRoot, proxyId, { procRoot, alive })
  if (!st.ok) return st
  const spec = String(st.listen_tcp || '')
  const colon = spec.lastIndexOf(':')
  const host = colon > 0 ? spec.slice(0, colon) : ''
  const port = colon > 0 ? Number(spec.slice(colon + 1)) : 0
  if (!host || !Number.isFinite(port) || port <= 0) return { ok: false, pid: st.pid, reason: 'bad_listen' }
  const listening = await waitListenAsync(host, port, timeoutMs, st.container ? 0 : st.pid, run)
  if (listening == null) return { ok: false, pending: true, pid: st.pid, reason: 'egress_listener_probe_unavailable' }
  if (!listening) return { ok: false, pid: st.pid, reason: 'not_listening' }
  return st
}

/** Async twin of `proxyEgressReady` (same verdicts). */
export async function proxyEgressReadyAsync(proxy, projectRoot, timeoutMs = 400, opts = {}) {
  const blocked = proxyBlockedReason(proxy)
  if (blocked) return { ok: false, reason: blocked }
  if (isLocalEgressProxy(proxy)) return { ok: true, mode: 'direct' }
  return egressListeningAsync(projectRoot, proxy?.id, timeoutMs, opts)
}

function processAlive(pid) {
  try {
    process.kill(pid, 0)
    return true
  } catch (e) {
    return e?.code === 'EPERM'
  }
}

/** `inspectEgressProcess` for the `process` runtime, reading /proc instead of spawning helpers. */
function inspectEgressProcessProcfs(projectRoot, proxyId, { procRoot = '/proc', alive = processAlive } = {}) {
  const dir = egressRunDir(projectRoot, proxyId)
  const pid = readPid(path.join(dir, 'egress.pid'))
  const configPath = path.join(dir, 'egress.json')
  const n = Number(pid)
  let owned = Number.isInteger(n) && n > 0 && alive(n)
  if (owned) {
    let exe = ''
    try {
      exe = fs.readlinkSync(path.join(procRoot, String(n), 'exe'))
    } catch {
      exe = ''
    }
    // A replaced binary keeps the old inode in this process (see ownsEgressProcess).
    if (exe.endsWith(' (deleted)')) owned = false
  }
  if (owned) {
    let cmdline = ''
    try {
      cmdline = fs.readFileSync(path.join(procRoot, String(n), 'cmdline'), 'utf8')
    } catch {
      cmdline = ''
    }
    owned = egressCmdlineMatches(cmdline, configPath)
  }
  if (!owned) return { ok: false, pid: pid || null, reason: 'not_running' }
  let listenTcp = ''
  try {
    listenTcp = String(JSON.parse(fs.readFileSync(configPath, 'utf8')).listen_tcp || '')
  } catch {
    listenTcp = ''
  }
  return { ok: true, pid, listen_tcp: listenTcp }
}

async function waitListenAsync(host, port, timeoutMs = 8000, ownerPid = 0, run = shAsync) {
  const h = host || '127.0.0.1'
  const start = Date.now()
  do {
    const r = await run(listenProbeArgs(port, ownerPid), { timeout: 2000 })
    if (!r.ok) return null
    if (listenLinesMatch(r.stdout, h, port, ownerPid)) return true
    if (Date.now() - start >= timeoutMs) break
    await delay(100)
  } while (Date.now() - start < timeoutMs)
  return false
}

export function boundProxyUrl(proxy) {
  if (isLocalEgressProxy(proxy)) return ''
  assertProxyAllowed(proxy)
  return socksProxyUrl(proxy)
}

// reqwest's order for an https destination; HTTP_PROXY only covers http:// destinations.
const LOCAL_PROXY_ENV_KEYS = Object.freeze(['HTTPS_PROXY', 'https_proxy', 'ALL_PROXY', 'all_proxy'])

/**
 * Deployment proxy behind a local Codex slot. A host-launched Codex kernel would
 * read these variables on its own while node-fetch ignores them, splitting one
 * account across two exits; Node resolves the URL once and hands the kernel the
 * same value. NO_PROXY does not apply: the exit is chosen per slot, not per host.
 */
export function localEgressProxyUrl(env = process.env) {
  for (const key of LOCAL_PROXY_ENV_KEYS) {
    const value = String(env?.[key] || '').trim()
    if (value) return value.replace(/^socks5:\/\//i, 'socks5h://')
  }
  return ''
}

const EGRESS_STOP_TIMEOUT_MS = 8000
const EGRESS_KILL_GRACE_MS = 3000

function egressProcessAbsent(pid) {
  const n = Number(pid)
  if (!Number.isInteger(n) || n <= 0) return true
  if (process.platform === 'linux') {
    try {
      return !fs.existsSync(`/proc/${n}`)
    } catch {
      return true
    }
  }
  return !pidAlive(n)
}

async function waitEgressReap(pid, timeoutMs) {
  const start = Date.now()
  while (Date.now() - start < timeoutMs) {
    if (egressProcessAbsent(pid)) return { ok: true }
    await delay(EGRESS_POLL_MS)
  }
  return { ok: false, error: 'egress_reap_timeout', pid }
}

/** Wait for an egress PID to exit after SIGTERM, then SIGKILL if needed. */
export async function waitEgressExit(
  pid,
  { termTimeoutMs = EGRESS_STOP_TIMEOUT_MS, killGraceMs = EGRESS_KILL_GRACE_MS } = {},
) {
  if (egressProcessAbsent(pid)) return { ok: true }
  const termStart = Date.now()
  while (Date.now() - termStart < termTimeoutMs) {
    if (egressProcessAbsent(pid)) return { ok: true }
    if (!pidAlive(pid)) break
    await delay(EGRESS_POLL_MS)
  }
  if (egressProcessAbsent(pid)) return { ok: true }
  const killed = sh(pidNamespaceCommand(['sh', '-c', `kill -KILL ${Number(pid)} 2>/dev/null`]))
  if (!killed.ok && pidAlive(pid)) return { ok: false, error: 'egress_kill_failed', pid }
  const reaped = await waitEgressReap(pid, killGraceMs)
  if (!reaped.ok) return reaped
  return { ok: true }
}

export async function waitPortReleased(host, port, timeoutMs = 3000) {
  const start = Date.now()
  while (Date.now() - start < timeoutMs) {
    const listening = portListening(host, port)
    if (listening === false) return { ok: true }
    if (listening == null) return { ok: false, error: 'egress_listener_probe_unavailable', port }
    await delay(EGRESS_POLL_MS)
  }
  return { ok: false, error: 'egress_port_busy', port }
}

async function waitForListenerPid(host, port, timeoutMs = 8000) {
  const start = Date.now()
  while (Date.now() - start < timeoutMs) {
    const probe = sh(['ss', '-H', '-ltnp', `sport = :${Number(port)}`], { timeout: 2000 })
    const match = probe.stdout.match(/pid=(\d+)/)
    if (match) return Number(match[1])
    await delay(100)
  }
  return 0
}

const EGRESS_LOG_MAX_BYTES = 10 * 1024 * 1024
const EGRESS_LOG_MAX_BACKUPS = 2

export function rotateEgressLogIfOversized(
  logPath,
  { maxBytes = EGRESS_LOG_MAX_BYTES, maxBackups = EGRESS_LOG_MAX_BACKUPS } = {},
) {
  try {
    const st = fs.lstatSync(logPath)
    if (st.isSymbolicLink() || st.size < maxBytes) return false
  } catch {
    return false
  }
  try {
    fs.rmSync(`${logPath}.${maxBackups}`, { force: true })
  } catch {}
  for (let i = maxBackups - 1; i >= 1; i--) {
    const src = `${logPath}.${i}`
    const dst = `${logPath}.${i + 1}`
    try {
      if (fs.existsSync(src) && !fs.lstatSync(src).isSymbolicLink()) fs.renameSync(src, dst)
    } catch {}
  }
  try {
    fs.renameSync(logPath, `${logPath}.1`)
    return true
  } catch {
    return false
  }
}

function openEgressLogFd(logPath) {
  rotateEgressLogIfOversized(logPath)
  try {
    if (fs.lstatSync(logPath).isSymbolicLink()) return null
  } catch {}
  const flags = fs.constants.O_WRONLY | fs.constants.O_CREAT | fs.constants.O_APPEND | (fs.constants.O_NOFOLLOW || 0)
  return fs.openSync(logPath, flags, 0o600)
}

function spawnDetachedEgress(bin, cfgPath) {
  return new Promise((resolve) => {
    const logPath = path.join(path.dirname(cfgPath), 'egress.log')
    let logFd = null
    try {
      logFd = openEgressLogFd(logPath)
    } catch {}
    const stdio = logFd != null ? ['ignore', logFd, logFd] : 'ignore'
    const env = { ...process.env, KIN_EGRESS_LOG_FILE: logPath }
    let child
    try {
      child = spawn(bin, ['-config', cfgPath], { detached: true, stdio, env })
    } finally {
      if (logFd != null) {
        try {
          fs.closeSync(logFd)
        } catch {}
      }
    }
    let settled = false
    const finish = (result) => {
      if (settled) return
      settled = true
      resolve(result)
    }
    child.once('error', (error) => {
      finish({ ok: false, error: `egress_spawn_failed: ${error.code || error.message}` })
    })
    child.once('spawn', () => {
      child.unref()
      finish({ ok: true, pid: child.pid })
    })
    setTimeout(() => {
      if (child.pid) {
        child.unref()
        finish({ ok: true, pid: child.pid })
        return
      }
      finish({ ok: false, error: 'egress_spawn_failed: no pid' })
    }, 500)
  })
}

function portListening(host, port, ownerPid = 0) {
  const h = host || '127.0.0.1'
  // A TCP connect is traffic to the transparent forwarder, not a passive
  // readiness check. Inspect LISTEN sockets without entering its data path.
  const r = sh(listenProbeArgs(port, ownerPid), { timeout: 2000 })
  if (!r.ok) return null
  return listenLinesMatch(r.stdout, h, port, ownerPid)
}

function listenProbeArgs(port, ownerPid) {
  return ownerPid ? ['ss', '-H', '-ltnp', `sport = :${Number(port)}`] : ['ss', '-H', '-ltn', `sport = :${Number(port)}`]
}

function listenLinesMatch(stdout, h, port, ownerPid) {
  return String(stdout || '')
    .split('\n')
    .some((line) => {
      const fields = line.trim().split(/\s+/)
      const local = fields[3]
      const addressMatches =
        local === `${h}:${port}` || local === `0.0.0.0:${port}` || local === `*:${port}` || local === `[::]:${port}`
      if (!addressMatches) return false
      if (!ownerPid) return true
      return new RegExp(`pid=${ownerPid}(?:\\D|$)`).test(fields.at(-1) || '')
    })
}

function waitListen(host, port, timeoutMs = 8000, ownerPid = 0) {
  const start = Date.now()
  while (Date.now() - start < timeoutMs) {
    const listening = portListening(host, port, ownerPid)
    if (listening !== false) return listening
    sleepMsSync(100)
  }
  return false
}

async function waitForEgressListen(host, port, ownerPid) {
  const deadline = Date.now() + 8000
  do {
    const listening = portListening(host, port, ownerPid)
    if (listening !== false) return listening
    // One slow helper must not block requests or probes for other exits.
    await delay(EGRESS_POLL_MS)
  } while (Date.now() < deadline)
  return false
}

export function ensureLocalProxyEgress(proxy, { runDocker = docker, runIp = ipRoute } = {}) {
  const proxyId = proxy?.id || LOCAL_EGRESS_ID
  const name = networkName(proxyId)
  const br = bridgeName(proxyId)
  if (!name) return { ok: false, error: 'proxy_id_required' }
  const existing = inspectEgressNetwork(proxyId, runDocker)
  if (existing?.subnet) return { ok: true, mode: 'local', ...existing, reused: true, proxy_id: proxyId }
  const subnet = subnetArgsOrFallback(proxyId, runDocker, runIp)
  if (subnet.error) return { ok: false, error: subnet.error.message, code: subnet.error.code }
  const created = runDocker([
    'network',
    'create',
    '--ipv6=false',
    ...subnet.args,
    '--opt',
    `com.docker.network.bridge.name=${br}`,
    '--opt',
    'com.docker.network.bridge.enable_ip_masquerade=true',
    '--opt',
    'com.docker.network.bridge.enable_icc=false',
    name,
  ])
  if (!created.ok && !/already exists/i.test(created.stderr || '')) {
    return { ok: false, error: created.stderr || 'docker network create failed' }
  }
  const info = inspectEgressNetwork(proxyId, runDocker)
  if (!info?.subnet) return { ok: false, error: 'local egress network missing subnet' }
  return { ok: true, mode: 'local', ...info, reused: false, proxy_id: proxyId }
}

const egressStarts = new Map()

/**
 * One stop/start sequence per proxy at a time. The pid file is written only after
 * spawn, and fleet refresh stops every helper for the config before starting.
 */
export async function runExclusiveProxyEgress(projectRoot, proxyId, fn) {
  const key = egressRunDir(projectRoot || '', proxyId || '')
  const run = (egressStarts.get(key) || Promise.resolve()).then(() => fn())
  const tail = run.catch(() => {})
  egressStarts.set(key, tail)
  try {
    return await run
  } finally {
    if (egressStarts.get(key) === tail) egressStarts.delete(key)
  }
}

export async function ensureProxyEgress(projectRoot, proxy, opts = {}) {
  if (isLocalEgressProxy(proxy)) return ensureLocalProxyEgress(proxy, { runDocker: opts.runDocker })
  return runExclusiveProxyEgress(projectRoot, proxy?.id, () => {
    if (opts.shouldStart && !opts.shouldStart()) return { ok: false, error: 'probe_superseded' }
    return startProxyEgress(projectRoot, proxy, opts)
  })
}

export async function startProxyEgress(
  projectRoot,
  proxy,
  {
    runDocker = docker,
    runIptables = iptables,
    dnsUpstream = configuredDnsUpstream(),
    // Per outlet, off this proxy's own row. An explicit value still wins so
    // callers that already resolved it (bulk apply, tests) do not re-read.
    dnsEmptyTypes = proxyDnsEmptyTypes(proxy),
    poolConfig = configuredProxyPoolConfig(),
    bin,
    engine,
    ports,
    listenHost: listenHostOverride,
  } = {},
) {
  const blocked = proxyBlockedReason(proxy)
  if (blocked) return { ok: false, error: blocked }
  const proxyId = proxy?.id
  const proxyUrl = boundProxyUrl(proxy)
  if (!proxyId || !proxyUrl) return { ok: false, error: 'bound SOCKS5 id and url required; refusing fallback' }
  const net = ensureEgressNetwork(proxyId, runDocker)
  if (!net.ok) return net
  const listenHost = listenHostOverride || net.gateway || gatewayFromSubnet(net.subnet)
  if (!listenHost) return { ok: false, error: 'egress network gateway missing' }
  const selectedPorts = ports || resolveEgressPorts(projectRoot, proxyId)
  const chain = chainName(proxyId)
  const plan = iptablesPlan({
    chain,
    bridge: net.bridge,
    subnet: net.subnet,
    tcpPort: selectedPorts.tcp,
    dnsPort: selectedPorts.dns,
  })
  const rules = applyIptables(plan, runIptables)
  if (!rules.ok) return rules
  const started = await startEgressProcess({
    projectRoot,
    proxyId,
    proxyUrl,
    tcpPort: selectedPorts.tcp,
    dnsPort: selectedPorts.dns,
    listenHost,
    dnsUpstream,
    dnsEmptyTypes,
    domainForward: proxy?.domain_forward === true,
    poolConfig,
    proxy,
    runDocker,
    ...(bin ? { bin } : {}),
    ...(engine ? { engine } : {}),
  })
  if (!started.ok) return started
  const listening = await waitForEgressListen(listenHost, selectedPorts.tcp, selectedPorts.tcp > 0 ? started.pid : 0)
  if (listening == null) return { ok: false, error: 'egress_listener_probe_unavailable', pid: started.pid }
  if (!listening)
    return { ok: false, error: `kin-egress ${listenHost}:${selectedPorts.tcp} did not listen`, pid: started.pid }
  return {
    ok: true,
    network: net.name,
    bridge: net.bridge,
    subnet: net.subnet,
    gateway: listenHost,
    ports: selectedPorts,
    pid: started.pid,
    proxy_id: proxyId,
  }
}

export const BRIDGE_NF_CALL_IPTABLES = '/proc/sys/net/bridge/bridge-nf-call-iptables'

/**
 * Whether bridged traffic reaches iptables at all.
 *
 * Both barriers between VMs sharing the folded bridge live in iptables — our
 * FORWARD drop and Docker's own isolation chain from `enable_icc=false`. Neither
 * sees a packet unless br_netfilter is loaded and bridge-nf-call-iptables is on.
 * With it off they are inert and every VM on the node can reach every other,
 * silently and with nothing in any log to say so.
 *
 * An unreadable path means the module is not loaded, which has the same effect,
 * so it counts as off rather than unknown. A per-VM bridge carries one VM and
 * does not depend on this.
 */
export function bridgeNetfilterEnabled(readFile = (p) => fs.readFileSync(p, 'utf8')) {
  try {
    return String(readFile(BRIDGE_NF_CALL_IPTABLES) || '').trim() === '1'
  } catch {
    return false
  }
}

/**
 * Bring the node's one shared helper in line with its membership.
 *
 * Membership arrives as `{ vmId, ip, proxyUrl }` per VM. The route table is
 * written into the helper's config, so a VM joining or leaving is a config
 * rewrite plus SIGHUP — `egressRebuildKey` hashes only the fields that need a
 * new container, and routes are not among them, so established connections
 * survive another VM's arrival.
 *
 * With no routable member the helper is stopped rather than left running on a
 * stale table. The network and its rules stay: the FORWARD drop keeps holding,
 * and REDIRECT to a port nobody listens on refuses traffic rather than letting
 * it out, so a node between VMs is closed, not open.
 */
export async function startSharedEgress(
  projectRoot,
  {
    nodeId = '',
    members = [],
    runDocker = docker,
    runIptables = iptables,
    runIp = ipRoute,
    dnsUpstream = configuredDnsUpstream(),
    // Go engine falls back to intersection (`configuredSharedDnsEmptyTypes`);
    // Rust engine emits independent per-route `dns_empty_types` and `domain_forward`.
    dnsEmptyTypes,
    poolConfig = configuredProxyPoolConfig(),
    proxies,
    bin,
    engine,
    ports,
    listenHost: listenHostOverride,
    startProcess = startEgressProcess,
    stopProcess = stopEgressProcess,
    waitListening = waitForEgressListen,
    bridgeNetfilter = bridgeNetfilterEnabled,
  } = {},
) {
  const proxyId = sharedEgressId(nodeId)
  const baseRoutes = sharedRoutes(members)
  const unrouted = unroutedMembers(members)
  if (!baseRoutes.length) {
    const stopped = stopProcess(projectRoot, proxyId, { runDocker })
    return {
      ok: true,
      proxy_id: proxyId,
      routes: 0,
      unrouted,
      stopped: true,
      reason: 'no_routable_members',
      ...stopped,
    }
  }
  // Checked before any VM is placed on the folded bridge: with bridged traffic
  // bypassing iptables, nothing separates the VMs that would share it.
  if (!bridgeNetfilter()) {
    return {
      ok: false,
      error: 'bridge_netfilter_disabled',
      hint: 'load br_netfilter and set net.bridge.bridge-nf-call-iptables=1; without it VMs on the shared bridge are not isolated from each other',
    }
  }
  const resolvedBin =
    bin !== undefined
      ? { ok: true, bin, engine: engine || (isRustEgressBin(bin) ? 'rust' : 'go') }
      : resolveEgressBin({ projectRoot, warn: () => {} })
  if (!resolvedBin.ok) return { ok: false, error: resolvedBin.error, code: resolvedBin.code }
  const effEngine = engine || resolvedBin.engine
  const effDnsEmptyTypes = Array.isArray(dnsEmptyTypes)
    ? dnsEmptyTypes
    : effEngine === 'go'
      ? configuredSharedDnsEmptyTypes(members)
      : []
  const routes = enrichSharedRoutesForEngine(baseRoutes, {
    engine: effEngine,
    proxies,
    poolConfig,
    members,
    topDnsEmptyTypes: effDnsEmptyTypes,
  })
  const net = ensureSharedEgressNetwork(nodeId, runDocker, { runIp })
  if (!net.ok) return net
  const listenHost = listenHostOverride || net.gateway || gatewayFromSubnet(net.subnet)
  if (!listenHost) return { ok: false, error: 'shared egress network gateway missing' }
  const selectedPorts = ports || resolveEgressPorts(projectRoot, proxyId)
  const plan = sharedIptablesPlan({
    chain: sharedChainName(nodeId),
    bridge: net.bridge,
    subnet: net.subnet,
    tcpPort: selectedPorts.tcp,
    dnsPort: selectedPorts.dns,
  })
  const rules = applyIptables(plan, runIptables)
  if (!rules.ok) return rules
  const started = await startProcess({
    projectRoot,
    proxyId,
    // A shared helper has no upstream of its own; every VM leaves through the
    // one its route names.
    proxyUrl: '',
    routes,
    tcpPort: selectedPorts.tcp,
    dnsPort: selectedPorts.dns,
    listenHost,
    dnsUpstream,
    dnsEmptyTypes: effDnsEmptyTypes,
    poolConfig,
    engine: effEngine,
    runDocker,
    ...(bin ? { bin } : {}),
  })
  if (!started.ok) return started
  const listening = await waitListening(listenHost, selectedPorts.tcp, selectedPorts.tcp > 0 ? started.pid : 0)
  if (listening == null) return { ok: false, error: 'egress_listener_probe_unavailable', pid: started.pid }
  if (!listening)
    return { ok: false, error: `kin-egress ${listenHost}:${selectedPorts.tcp} did not listen`, pid: started.pid }
  return {
    ok: true,
    proxy_id: proxyId,
    network: net.name,
    bridge: net.bridge,
    subnet: net.subnet,
    gateway: listenHost,
    listen_tcp: `${listenHost}:${selectedPorts.tcp}`,
    routes: routes.length,
    unrouted,
    pid: started.pid,
    reused: started.reused === true,
    reloaded: started.reloaded === true,
  }
}

/**
 * One stop/start sequence at a time for the node's shared helper, for the same
 * reason per-proxy starts are serialised: the pid file is written only after
 * spawn, so two concurrent membership changes could otherwise both spawn.
 */
export async function ensureSharedEgress(projectRoot, opts = {}) {
  return runExclusiveProxyEgress(projectRoot, sharedEgressId(opts?.nodeId), () => startSharedEgress(projectRoot, opts))
}

/**
 * Reload or restart a node's shared helper from its on-disk `egress.json` route
 * table inside a single acquisition of `runExclusiveProxyEgress`.
 *
 * Reading `persistedEgressRoutes` under the lock ensures a concurrent slot boot
 * cannot have its newly merged route overwritten by a stale snapshot, and avoids
 * claiming/leaking `shared-claims.json` entries when healing a stopped helper.
 */
export async function reloadSharedEgress(
  projectRoot,
  {
    nodeId = '',
    dnsUpstream,
    dnsEmptyTypes,
    resolveDnsEmptyTypes = null,
    readRoutes = persistedEgressRoutes,
    start = startSharedEgress,
    ...opts
  } = {},
) {
  const sharedId = sharedEgressId(nodeId)
  return runExclusiveProxyEgress(projectRoot, sharedId, async () => {
    const routes = readRoutes(projectRoot, sharedId)
    if (!routes.length) return { ok: true, proxy_id: sharedId, skipped: true, routes: 0 }
    const members = routesAsMembers(routes)
    const emptyTypes =
      typeof resolveDnsEmptyTypes === 'function' ? resolveDnsEmptyTypes(members, routes) : dnsEmptyTypes
    return start(projectRoot, {
      ...opts,
      nodeId,
      members,
      ...(dnsUpstream !== undefined ? { dnsUpstream } : {}),
      ...(emptyTypes !== undefined ? { dnsEmptyTypes: emptyTypes } : {}),
    })
  })
}

/** The route table the helper is currently configured with, as written on disk. */
export function persistedEgressRoutes(projectRoot, proxyId) {
  try {
    const cfg = JSON.parse(fs.readFileSync(path.join(egressRunDir(projectRoot, proxyId), 'egress.json'), 'utf8'))
    return Array.isArray(cfg?.routes) ? cfg.routes : []
  } catch {
    return []
  }
}

/**
 * How long a claim on an address stays trusted.
 *
 * A claim is dropped by the slot that made it once its container is attached.
 * One left behind means the process died between claiming and attaching, so it
 * has to expire — but not before a slow slot start finishes, or the claim is
 * gone while the VM it belongs to is still coming up. Slot starts are bounded
 * by their own timeouts well inside this.
 */
export const SHARED_CLAIM_TTL_MS = 10 * 60 * 1000

function claimsFile(projectRoot, nodeId) {
  return path.join(egressRunDir(projectRoot, sharedEgressId(nodeId)), 'shared-claims.json')
}

/**
 * Addresses promised to slots that are still starting.
 *
 * A VM is routed before its container exists, so between the two it holds an
 * address that `docker network inspect` cannot see. Without this record a
 * second slot starting in that window reads the network, does not find the
 * first VM, and both hands its address to someone else and prunes its route —
 * taking a VM that is already running offline.
 *
 * Expired entries are dropped on read, so a crashed starter cannot hold an
 * address forever.
 */
export function readSharedClaims(projectRoot, nodeId, now = Date.now()) {
  let doc
  try {
    doc = JSON.parse(fs.readFileSync(claimsFile(projectRoot, nodeId), 'utf8'))
  } catch {
    return {}
  }
  const out = {}
  for (const [vmId, entry] of Object.entries(doc?.claims || {})) {
    const ip = String(entry?.ip || '').trim()
    const at = Number(entry?.at)
    if (!ip || !Number.isFinite(at) || now - at > SHARED_CLAIM_TTL_MS) continue
    out[vmId] = { ip, at }
  }
  return out
}

function writeSharedClaims(projectRoot, nodeId, claims) {
  const file = claimsFile(projectRoot, nodeId)
  fs.mkdirSync(path.dirname(file), { recursive: true, mode: 0o700 })
  writeConfigAtomic(file, `${JSON.stringify({ claims }, null, 2)}\n`)
}

/** Record that `vmId` holds `ip` while its container is created. */
export function claimSharedIp(projectRoot, nodeId, vmId, ip, now = Date.now()) {
  const claims = readSharedClaims(projectRoot, nodeId, now)
  claims[String(vmId)] = { ip: String(ip), at: now }
  writeSharedClaims(projectRoot, nodeId, claims)
  return claims
}

/**
 * Drop a claim once the container is attached and the network can speak for it.
 * Safe to call when there is nothing to drop.
 */
export function releaseSharedIp(projectRoot, nodeId, vmId) {
  const claims = readSharedClaims(projectRoot, nodeId)
  if (!(String(vmId) in claims)) return claims
  delete claims[String(vmId)]
  writeSharedClaims(projectRoot, nodeId, claims)
  return claims
}

/**
 * Make one VM routable through its node's shared helper.
 *
 * Used from the slot boot path, which holds one VM and has no access to the VM
 * store. The membership is therefore rebuilt from three things available there:
 * the addresses the shared network currently holds, the addresses promised to
 * slots that are still starting, and the table the helper is already
 * configured with.
 *
 * All of it runs under one acquisition of the node's lock — reading, allocating
 * and publishing together. Computing a whole-table replacement outside the lock
 * and only serialising the publish lets two slots start from one snapshot, and
 * the later publish drops the earlier slot's route: its container is up and has
 * no way out. The lock is taken once rather than nested, because
 * runExclusiveProxyEgress chains on its key and would wait on itself.
 *
 * A starting slot's address cannot be seen on the network yet, which is why
 * claims exist: without them a second slot would hand out an address already
 * promised, and prune the first slot's route as though that VM had left.
 *
 * Returns the address to record on the VM, and the claim the caller must
 * release once the container is attached.
 */
export async function ensureSharedEgressForVm(
  projectRoot,
  vm,
  { runDocker = docker, runIp = ipRoute, readRoutes = persistedEgressRoutes, now = Date.now, ...opts } = {},
) {
  const nodeId = sharedNodeIdForVm(vm)
  const vmId = String(vm?.id || '')
  const proxyUrl = boundProxyUrl(vm?.proxy)
  if (!proxyUrl) return { ok: false, error: 'bound SOCKS5 url required; refusing fallback' }
  if (!vmId) return { ok: false, error: 'vm id required for a shared address claim' }
  return runExclusiveProxyEgress(projectRoot, sharedEgressId(nodeId), async () => {
    const net = ensureSharedEgressNetwork(nodeId, runDocker, { runIp })
    if (!net.ok) return net
    const live = sharedEndpointIps(nodeId, runDocker)
    if (!live.ok) return { ok: false, error: 'shared_network_unreadable' }
    const at = now()
    const claims = readSharedClaims(projectRoot, nodeId, at)
    // Another slot's promised address is as taken as one already on the bridge.
    const others = Object.entries(claims)
      .filter(([id]) => id !== vmId)
      .map(([, c]) => c.ip)
    // This VM's own endpoint is in the live set once its container is attached,
    // so ownership is compared rather than membership: counting its own address
    // as taken would renumber it on every restart.
    const selfContainer = String(vm?.runtime?.container || '')
    const heldByOthers = live.items.filter((addr) => !selfContainer || live.owners?.[addr] !== selfContainer)
    let ip
    try {
      ip = assignSharedIp(vm, { subnet: net.subnet, taken: [...heldByOthers, ...others] }).ip
    } catch (e) {
      return { ok: false, error: e?.message || 'shared_ip_allocation_failed', code: 'shared_subnet_full' }
    }
    // Claimed before the table is published, so a slot starting next sees it
    // even though its container does not exist yet.
    claimSharedIp(projectRoot, nodeId, vmId, ip, at)
    const existing = readRoutes(projectRoot, sharedEgressId(nodeId))
    const pruned = pruneSharedRoutes(existing, live.items, { keep: [ip, ...others] })
    const prevEntityByIp = new Map(
      pruned.filter((r) => r?.entity_id).map((r) => [String(r.vm_ip || '').trim(), String(r.entity_id).trim()]),
    )
    const prevProxyIdByIp = new Map(
      pruned.filter((r) => r?.proxy_id).map((r) => [String(r.vm_ip || '').trim(), String(r.proxy_id).trim()]),
    )
    const routes = mergeSharedRoute(pruned, { vmId, ip, proxyUrl })
    const members = routesAsMembers(routes).map((m) => {
      if (m.ip === ip) return { ...m, vmId, entityKind: 'vm', proxy: vm?.proxy }
      const prevId = prevEntityByIp.get(m.ip) || ''
      const prevProxyId = prevProxyIdByIp.get(m.ip) || ''
      return {
        ...m,
        ...(prevId ? { vmId: prevId, entityKind: 'vm' } : {}),
        ...(prevProxyId ? { proxyId: prevProxyId } : {}),
      }
    })
    const started = await startSharedEgress(projectRoot, {
      nodeId,
      members,
      runDocker,
      runIp,
      ...opts,
    })
    if (!started.ok) {
      // Nothing was published, so holding the address would only block it.
      releaseSharedIp(projectRoot, nodeId, vmId)
      return started
    }
    return { ...started, ip, subnet: net.subnet, dropped: existing.length - pruned.length }
  })
}

export function stopProxyEgress(projectRoot, proxyId, { subnet, runDocker = docker, runIptables = iptables } = {}) {
  // A node's local row owns nothing here; its bridge name is the control plane's px-local one.
  if (localEgressNodeId(proxyId)) return { ok: true, skipped: 'node_local' }
  const net = inspectEgressNetwork(proxyId, runDocker)
  // Read back the started pair; a probed port is not recoverable from the hash.
  const teardownPorts = persistedEgressPorts(projectRoot, proxyId) || portsForProxy(proxyId)
  const plan = iptablesPlan({
    chain: chainName(proxyId),
    bridge: bridgeName(proxyId),
    subnet: subnet || net?.subnet || '0.0.0.0/0',
    tcpPort: teardownPorts.tcp,
    dnsPort: teardownPorts.dns,
  })
  removeIptables(plan, runIptables)
  stopEgressProcess(projectRoot, proxyId)
  if (net?.name) runDocker(['network', 'rm', net.name])
  return { ok: true }
}

/**
 * The mode a newly created VM is given.
 *
 * Opt-in: a node only folds onto one bridge once someone turns it on. The plan
 * called for new VMs to default to shared, but that would move every VM created
 * after this merge onto a path no real fleet has run yet, with no step in
 * between. An operator can switch one host on, watch it, and switch it back —
 * and the mode a VM already holds is unaffected either way, since that is
 * recorded on the VM.
 */
export function configuredNetworkMode() {
  if (!isDbOpen()) return 'per-vm'
  try {
    return normalizeNetworkMode(new SettingsRepo(getDb()).get('proxy_pool_config')?.egress_network_mode)
  } catch {
    return 'per-vm'
  }
}

/**
 * Docker network arguments for a VM's slot container.
 *
 * A shared-network VM is addressed explicitly, because the helper's route table
 * is keyed on that exact address. Letting Docker assign one would put the VM on
 * the bridge with an address no route names — refused fail-closed, which is the
 * good case — or with an address another VM's route names, which is not. So a
 * shared VM with no recorded address is an error here rather than a container
 * that boots onto the wrong footing.
 */
export function slotNetworkArgs(vm) {
  const network = slotNetworkForVm(vm)
  if (!network) return { ok: false, error: 'bound SOCKS5 network required; refusing host/bridge fallback' }
  if (!isSharedModeVm(vm)) return { ok: true, network, args: ['--network', network] }
  const ip = sharedIpOf(vm)
  if (!ip) return { ok: false, error: 'shared_ip_missing' }
  return { ok: true, network, ip, args: ['--network', network, '--ip', ip] }
}

export function slotNetworkForVm(vm, _env = process.env) {
  // The VM's own mode, not the setting: a VM attached to the shared network at
  // a fixed address must keep resolving to it even after the setting is turned
  // back off.
  if (isSharedModeVm(vm)) return sharedNetworkName(sharedNodeIdForVm(vm))
  const id = vm?.proxy?.id
  if (!id) return ''
  return networkName(id)
}
