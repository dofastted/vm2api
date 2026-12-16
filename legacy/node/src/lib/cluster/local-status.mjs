/**
 * The control plane's own link status for the cluster page's local board.
 *
 * NAT is judged from the outside: a directly connected node reports the source
 * address it sees for our SSH session (`$SSH_CLIENT`); if that address is not
 * on any local interface, the control plane sits behind NAT. The same node then
 * dials back to that address on the panel port to tell whether the panel is
 * reachable from the internet. No third-party IP service is involved.
 */

import fs from 'node:fs'
import net from 'node:net'
import os from 'node:os'
import { dockerInfo, dockerJson, localDocker } from './docker-remote.mjs'
import { computeCpuPctDelta, diskFigures, parseProcMeminfo, parseProcStatCpu } from './node-host.mjs'
import { execCollect } from './ssh-link.mjs'
import { readRoutingConfigFile } from '../core/config.mjs'
import { probeLocalKvm } from '../vm/kvm-host.mjs'

/** `$SSH_CLIENT` = "<client ip> <client port> <server port>". */
export function parseSshClient(raw) {
  const ip =
    String(raw || '')
      .trim()
      .split(/\s+/)[0] || ''
  return net.isIP(ip) ? ip : null
}

/** IPv4-mapped IPv6 (`::ffff:1.2.3.4`) compares as the embedded IPv4. */
function canonicalIp(ip) {
  const s = String(ip || '').toLowerCase()
  return s.startsWith('::ffff:') && net.isIPv4(s.slice(7)) ? s.slice(7) : s
}

export function localAddresses(interfaces = os.networkInterfaces()) {
  const out = []
  for (const list of Object.values(interfaces)) {
    for (const addr of list || []) {
      if (!addr.internal) out.push(canonicalIp(addr.address))
    }
  }
  return [...new Set(out)]
}

/** true = behind NAT, false = public address is local, null = not observed. */
export function behindNat(publicIp, addresses) {
  if (!publicIp) return null
  return !addresses.includes(canonicalIp(publicIp))
}

const LOOPBACK = new Set(['127.0.0.1', '::1', 'localhost'])

async function controlPlane({ listen, containerName, docker }) {
  const inContainer = fs.existsSync('/.dockerenv')
  const out = {
    mode: inContainer ? 'container' : 'process',
    container: inContainer ? containerName || os.hostname() : null,
    network_mode: inContainer ? null : 'host',
    listen_host: listen.host,
    listen_port: listen.port,
    loopback_only: LOOPBACK.has(String(listen.host)),
  }
  if (!inContainer) return out
  try {
    const inspect = await dockerJson(docker, { path: `/containers/${encodeURIComponent(out.container)}/json` })
    out.network_mode = inspect?.HostConfig?.NetworkMode || null
  } catch {
    out.network_mode = null
  }
  return out
}

async function localDockerStatus(docker) {
  try {
    const info = await dockerInfo(docker)
    const slots = await dockerJson(docker, {
      path: `/containers/json?filters=${encodeURIComponent(JSON.stringify({ label: ['kin.vm=1'] }))}`,
    })
    return {
      ok: true,
      version: info.version,
      running: info.running,
      containers: info.containers,
      slots: slots.length,
      slots_mem: await slotContainersMemory(docker, slots),
      error: null,
    }
  } catch (err) {
    return {
      ok: false,
      version: null,
      running: null,
      containers: null,
      slots: null,
      slots_mem: null,
      error: err.message,
    }
  }
}

/** `docker stats` memory: usage minus inactive_file (cgroup v2) / total_inactive_file (v1). */
export function containerMemoryUsed(stats) {
  const m = stats?.memory_stats
  if (!m || !Number.isFinite(m.usage)) return null
  const inactive = Number(m.stats?.inactive_file ?? m.stats?.total_inactive_file ?? 0) || 0
  return Math.max(0, m.usage - inactive)
}

/**
 * Memory the running local slot containers use now (KVM: the guest RAM qemu has
 * touched). The cluster page subtracts it from host usage to get what everything
 * else on this host takes. One one-shot stats read per slot, only on this 30s-cached
 * path; any failed read gives null rather than an undercount.
 */
async function slotContainersMemory(docker, slots) {
  if (!slots.length) return 0
  const reads = await Promise.all(
    slots.map((c) =>
      dockerJson(docker, {
        path: `/containers/${encodeURIComponent(c.Id)}/stats?stream=false&one-shot=true`,
        timeoutMs: 5_000,
      })
        .then(containerMemoryUsed)
        .catch(() => null),
    ),
  )
  return reads.some((v) => v == null) ? null : reads.reduce((sum, v) => sum + v, 0)
}

let prevLocalCpuSample = null
let lastLocalCpuPct = null

if (process.platform === 'linux') {
  try {
    prevLocalCpuSample = parseProcStatCpu(fs.readFileSync('/proc/stat', 'utf8'))
  } catch {}
}

/**
 * Local host CPU + memory figures aligned with `node-host.mjs` and `/proc`:
 * - CPU uses `/proc/stat` busy/total delta when available (not `load1 / cores`).
 * - Memory uses `/proc/meminfo` `MemAvailable` on Linux (not `os.freemem()`).
 */
export function readLocalHostStats({
  platform = process.platform,
  readMeminfo = () => fs.readFileSync('/proc/meminfo', 'utf8'),
  readStat = () => fs.readFileSync('/proc/stat', 'utf8'),
  loadavgFn = () => os.loadavg(),
  cpusFn = () => os.cpus(),
  totalmemFn = () => os.totalmem(),
  freememFn = () => os.freemem(),
  prevCpu,
} = {}) {
  const cpus = cpusFn() || []
  const n = cpus.length || 1
  const [load1 = 0, load5 = 0, load15 = 0] = loadavgFn() || []

  let cpuPct = null
  if (platform === 'linux') {
    try {
      const curr = parseProcStatCpu(readStat())
      if (curr) {
        const baseline = prevCpu !== undefined ? prevCpu : prevLocalCpuSample
        const deltaPct = computeCpuPctDelta(baseline, curr)
        if (deltaPct != null) {
          cpuPct = deltaPct
          if (prevCpu === undefined) lastLocalCpuPct = deltaPct
        } else if (prevCpu === undefined && lastLocalCpuPct != null) {
          cpuPct = lastLocalCpuPct
        } else {
          cpuPct = Math.round(Math.min(1000, Math.max(0, ((curr.total - curr.idle) / curr.total) * 1000))) / 10
        }
        if (prevCpu === undefined) prevLocalCpuSample = curr
      }
    } catch {}
  }
  if (cpuPct == null) {
    cpuPct = Math.round(Math.min(1000, Math.max(0, (load1 / n) * 1000))) / 10
  }

  let memTotal = null
  let memFree = null
  let memUsed = null
  let memPct = null
  if (platform === 'linux') {
    try {
      const parsed = parseProcMeminfo(readMeminfo())
      if (parsed) {
        memTotal = parsed.total
        memFree = parsed.available
        memUsed = parsed.used
        memPct = parsed.pct
      }
    } catch {}
  }
  if (memTotal == null) {
    memTotal = totalmemFn()
    memFree = freememFn()
    memUsed = Math.max(0, memTotal - memFree)
    memPct = memTotal ? Math.round((memUsed / memTotal) * 1000) / 10 : 0
  }

  return {
    cpu_count: n,
    load1,
    load5,
    load15,
    cpu_pct: cpuPct,
    mem_total: memTotal,
    mem_free: memFree,
    mem_used: memUsed,
    mem_pct: memPct,
  }
}

/** Disk holding the control plane's data (the host's own filesystem, not the container layer). */
export function localDisk(dir = process.env.KIN_DATA_DIR || process.cwd()) {
  try {
    const st = fs.statfsSync(dir)
    return diskFigures(st.blocks * st.bsize, (st.blocks - st.bfree) * st.bsize, st.bavail * st.bsize)
  } catch {
    return diskFigures(null)
  }
}

// mountinfo escapes space, tab, newline and backslash in paths as \ooo octal (e.g. `\040`).
const unescapeMountinfo = (v) => v?.replace(/\\([0-7]{3})/g, (_, oct) => String.fromCharCode(Number.parseInt(oct, 8)))

/**
 * Every real block-device mount visible to the control plane. A container sees
 * its host disks through /proc/self/mountinfo (bind mounts included), so this
 * finds both the root disk and a second data disk without spawning `df`.
 * Returns [] on non-Linux or when mountinfo is unreadable; localDisk() stays
 * the single-disk fallback and is not changed. The options exist for tests.
 */
export function localDisks({
  platform = process.platform,
  readMountinfo = () => fs.readFileSync('/proc/self/mountinfo', 'utf8'),
  statfs = fs.statfsSync,
} = {}) {
  if (platform !== 'linux') return []
  let lines
  try {
    lines = readMountinfo().split('\n')
  } catch {
    return []
  }
  const seen = new Set()
  const disks = []
  for (const line of lines) {
    const sep = line.indexOf(' - ')
    if (sep < 0) continue
    const preFields = line.slice(0, sep).trim().split(/\s+/)
    const mount = unescapeMountinfo(preFields[4])
    const mountOpts = String(preFields[5] || '').split(',')
    const [fstype, rawSource] = line
      .slice(sep + 3)
      .trim()
      .split(/\s+/)
    const source = unescapeMountinfo(rawSource)
    if (!mount || !source || !source.startsWith('/dev/')) continue
    if (/^\/dev\/(loop\d+|sr\d+|cdrom|fd\d+)/.test(source)) continue
    if (mount === '/boot' || mount === '/boot/efi') continue
    if (mount !== '/' && mountOpts.includes('ro')) continue
    if (/^(tmpfs|overlay|devtmpfs|proc|sysfs|cgroup2|squashfs|iso9660|udf|eromfs|cramfs)$/.test(fstype)) continue
    if (seen.has(source)) continue
    seen.add(source)
    try {
      const st = statfs(mount)
      const fig = diskFigures(st.blocks * st.bsize, (st.blocks - st.bfree) * st.bsize, st.bavail * st.bsize)
      if (fig.disk_total != null) {
        disks.push({ device: source, mount, total: fig.disk_total, used: fig.disk_used, pct: fig.disk_pct })
      }
    } catch {}
  }
  return disks
}

/**
 * @param {{ node: { id: string, label: string }, client: import('ssh2').Client } | null} observer
 */
async function natStatus({ observer, control, addresses }) {
  const base = { public_ip: null, observed_via: null, local_ips: addresses, behind_nat: null, inbound: null }
  if (!observer) return { ...base, note: '需要一个直连且已连接的节点来观测公网地址' }
  const seen = await execCollect(observer.client, 'printf %s "$SSH_CLIENT"', { timeoutMs: 10_000 }).catch(() => null)
  const publicIp = parseSshClient(seen?.stdout)
  const via = { id: observer.node.id, label: observer.node.label }
  if (!publicIp) return { ...base, observed_via: via, note: '远端没有返回 SSH_CLIENT' }
  const out = { ...base, public_ip: publicIp, observed_via: via, behind_nat: behindNat(publicIp, addresses) }
  if (control.loopback_only) return { ...out, inbound: 'loopback', note: `面板只监听 ${control.listen_host}` }
  const port = Number(control.listen_port)
  const target = net.isIPv6(publicIp) ? `[${publicIp}]` : publicIp
  // bash /dev/tcp avoids depending on nc/curl on the VPS; exit 124 = timeout.
  const probe = await execCollect(
    observer.client,
    `timeout 4 bash -c 'exec 3<>/dev/tcp/${publicIp}/${port}' 2>/dev/null && echo open || echo closed`,
    { timeoutMs: 10_000 },
  ).catch(() => null)
  const verdict = probe?.stdout.trim()
  return {
    ...out,
    inbound: verdict === 'open' || verdict === 'closed' ? verdict : null,
    note: verdict ? `${via.label} 回连 ${target}:${port}` : '回连探测失败',
  }
}

export async function collectLocalStatus({ listen, containerName, observer, docker = localDocker(), routing } = {}) {
  const addresses = localAddresses()
  let probeRouting = routing
  if (!probeRouting) {
    try {
      probeRouting = readRoutingConfigFile()
    } catch {
      probeRouting = null
    }
  }
  const [control, dockerStatus, kvm] = await Promise.all([
    controlPlane({ listen, containerName, docker }),
    localDockerStatus(docker),
    probeLocalKvm({ routing: probeRouting }),
  ])
  const nat = await natStatus({ observer, control, addresses })
  return {
    checked_at: new Date().toISOString(),
    control,
    nat,
    docker: dockerStatus,
    kvm,
    disk: localDisk(),
    disks: localDisks(),
  }
}
