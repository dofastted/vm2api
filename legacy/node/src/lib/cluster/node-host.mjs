/**
 * Extension-node host stats read over the existing SSH link, on the same scale
 * as the local panel host column: CPU = load1 / cores, memory = MemAvailable.
 * Remote nodes run no control-plane process, so the third figure is the sum of
 * Docker container memory (cgroup v2, minus inactive_file like `docker stats`).
 * The root filesystem line (`disk <KiB total> <KiB used> <KiB avail>`) feeds the
 * cluster page's disk column; it is optional so an odd `df` never hides the rest.
 */

import { shellQuote } from './remote-fs.mjs'

export const NODE_HOST_TIMEOUT_MS = 5_000

// POSIX `df -P`: 1024-byte blocks, one line per filesystem. Slots live on the login's
// home (Linux root: same disk as `/`; macOS: the Data volume, not the sealed system one).
const DISK_LINE = (target) => `df -Pk ${target} 2>/dev/null | awk 'NR==2{print "disk", $2, $3, $4}'`

// Tiny boot partitions are noise in a capacity column (same exclusion as the
// fleet's disk-watermark reports).
const BOOT_MOUNTS = new Set(['/boot', '/boot/efi'])

// One line per real block-device mount. The panel used to receive only `disk`
// (Linux: `/`, macOS: `$HOME`), so a second data disk such as /mnt/docker-data
// was invisible. Pseudo filesystems are excluded here; parseNodeHost keeps the
// old scalar fields untouched so older frontends stay compatible.
// `-l` keeps df off network filesystems: a stale NFS/CIFS mount would hang df, the
// whole script would hit NODE_HOST_TIMEOUT_MS, and the node would lose every host stat.
const DISK_MOUNTS_LINUX = [
  `df -Pkl -x tmpfs -x devtmpfs -x overlay -x squashfs -x efivarfs -x cgroup2`,
  `  -x proc -x sysfs -x devpts -x securityfs -x pstore -x bpf -x tracefs`,
  `  -x hugetlbfs -x mqueue -x debugfs -x configfs -x fusectl -x nsfs 2>/dev/null`,
  `  | awk 'NR>1 && index($1,"/dev/")==1 {print "diskmnt", $1, $6, $2, $3, $4}'`,
].join(' ')
const DISK_MOUNTS_DARWIN = `df -Pkl 2>/dev/null | awk 'NR>1 && index($1,"/dev/")==1 {print "diskmnt", $1, $6, $2, $3, $4}'`

const NODE_HOST_SCRIPT = [
  'grep "^cpu " /proc/stat | sed "s/^cpu /cpustat0 /" 2>/dev/null || true',
  'echo "ncpu $(nproc)"',
  'echo "load $(cat /proc/loadavg)"',
  "grep -E '^(MemTotal|MemAvailable):' /proc/meminfo",
  DISK_LINE('/'),
  DISK_MOUNTS_LINUX,
  'for d in /sys/fs/cgroup/system.slice/docker-*.scope /sys/fs/cgroup/docker/*; do',
  '  [ -r "$d/memory.current" ] || continue',
  `  echo "cg $(cat "$d/memory.current") $(awk '$1=="inactive_file"{print $2}' "$d/memory.stat" 2>/dev/null)"`,
  'done',
  'sleep 0.2',
  'grep "^cpu " /proc/stat | sed "s/^cpu /cpustat1 /" 2>/dev/null || true',
].join('\n')

export const NODE_HOST_COMMAND = `sh -c ${shellQuote(NODE_HOST_SCRIPT)}`

// macOS: same lines and units as /proc. Available = free + inactive + speculative + purgeable pages
// (what Activity Monitor can hand out without paging); slot memory = RSS of processes under ~/.vm2api.
const NODE_HOST_SCRIPT_DARWIN = [
  'echo "ncpu $(sysctl -n hw.ncpu)"',
  `echo "load $(sysctl -n vm.loadavg | tr -d '{}')"`,
  'echo "MemTotal: $(( $(sysctl -n hw.memsize) / 1024 ))"',
  `vm_stat | awk -v ps="$(sysctl -n hw.pagesize)" '/^Pages (free|inactive|speculative|purgeable):/{gsub(/\\./,"",$NF); n+=$NF} END{print "MemAvailable:", int(n*ps/1024)}'`,
  `ps -axo rss=,command= | awk -v root="$HOME/.vm2api/" 'index($0, root) && !index($0, "awk -v root"){s+=$1} END{print "cg", s*1024, 0}'`,
  DISK_LINE('"$HOME"'),
  DISK_MOUNTS_DARWIN,
].join('\n')

export const NODE_HOST_COMMAND_DARWIN = `sh -c ${shellQuote(NODE_HOST_SCRIPT_DARWIN)}`

export function nodeHostCommand(platform) {
  return platform === 'darwin' ? NODE_HOST_COMMAND_DARWIN : NODE_HOST_COMMAND
}

const num = (s) => {
  const n = Number(s)
  return Number.isFinite(n) ? n : null
}

/**
 * Disk figures on `df`'s scale: percent = used / (used + available), so blocks
 * reserved for root do not read as free. All null when the line was missing.
 */
export function diskFigures(total, used, avail) {
  if (!(total > 0) || used == null || avail == null || used < 0 || avail < 0 || used + avail <= 0) {
    return { disk_total: null, disk_used: null, disk_pct: null }
  }
  return {
    disk_total: total,
    disk_used: used,
    disk_pct: Math.round((used / (used + avail)) * 1000) / 10,
  }
}

/** Parse a `/proc/stat` `cpu ...` or `cpustatN ...` line into `{ idle, total }`. */
export function parseProcStatCpu(raw) {
  for (const line of String(raw || '').split('\n')) {
    const parts = line.trim().split(/\s+/)
    if (parts[0] !== 'cpu' && !parts[0]?.startsWith('cpustat')) continue
    const nums = parts
      .slice(1, 9)
      .map(num)
      .filter((v) => v != null && v >= 0)
    if (nums.length < 4) return null
    const idle = (nums[3] || 0) + (nums[4] || 0)
    const total = nums.reduce((sum, v) => sum + v, 0)
    return total > 0 ? { idle, total } : null
  }
  return null
}

/** Compute busy CPU percentage (0..100, 1 decimal) from two `/proc/stat` samples. */
export function computeCpuPctDelta(prev, curr) {
  if (!prev || !curr) return null
  const totalDelta = curr.total - prev.total
  if (!(totalDelta > 0)) return null
  const idleDelta = Math.max(0, curr.idle - prev.idle)
  const busyDelta = Math.max(0, totalDelta - idleDelta)
  return Math.round(Math.min(1000, Math.max(0, (busyDelta / totalDelta) * 1000))) / 10
}

/** Parse Linux `/proc/meminfo` (kB) into byte figures matching `free`'s available memory. */
export function parseProcMeminfo(raw) {
  let total = null
  let available = null
  let free = 0
  let buffers = 0
  let cached = 0
  let sreclaimable = 0
  for (const line of String(raw || '').split('\n')) {
    const parts = line.trim().split(/\s+/)
    const kb = num(parts[1])
    if (kb == null || kb < 0) continue
    const bytes = kb * 1024
    if (parts[0] === 'MemTotal:') total = bytes
    else if (parts[0] === 'MemAvailable:') available = bytes
    else if (parts[0] === 'MemFree:') free = bytes
    else if (parts[0] === 'Buffers:') buffers = bytes
    else if (parts[0] === 'Cached:') cached = bytes
    else if (parts[0] === 'SReclaimable:') sreclaimable = bytes
  }
  if (!(total > 0)) return null
  const avail = available != null ? available : Math.min(total, free + buffers + cached + sreclaimable)
  const used = Math.max(0, total - avail)
  return {
    total,
    available: avail,
    used,
    pct: Math.round((used / total) * 1000) / 10,
  }
}

/** Returns null when the essentials (cores, load, memory) are missing. */
export function parseNodeHost(stdout) {
  let cpuCount = null
  let load = []
  let memTotal = null
  let memAvailable = null
  let containersMem = null
  let cpuStat0 = null
  let cpuStat1 = null
  let disk = diskFigures(null)
  const disks = []
  for (const line of String(stdout || '').split('\n')) {
    const parts = line.trim().split(/\s+/)
    if (parts[0] === 'ncpu') cpuCount = num(parts[1])
    else if (parts[0] === 'load') load = parts.slice(1, 4).map(num)
    else if (parts[0] === 'cpustat0') cpuStat0 = parseProcStatCpu(line)
    else if (parts[0] === 'cpustat1') cpuStat1 = parseProcStatCpu(line)
    else if (parts[0] === 'MemTotal:') memTotal = num(parts[1]) * 1024
    else if (parts[0] === 'MemAvailable:') memAvailable = num(parts[1]) * 1024
    else if (parts[0] === 'disk') {
      const [total, used, avail] = parts.slice(1, 4).map((v) => {
        const kib = num(v)
        return kib == null ? null : kib * 1024
      })
      disk = diskFigures(total, used, avail)
    } else if (parts[0] === 'diskmnt') {
      // diskmnt <device> <mount> <total-KiB> <used-KiB> <avail-KiB>
      const device = parts[1]
      const mount = parts[2]
      const [total, used, avail] = parts.slice(3, 6).map((v) => {
        const kib = num(v)
        return kib == null ? null : kib * 1024
      })
      const fig = diskFigures(total, used, avail)
      // Only real block devices with an absolute mount point; `df` may still
      // print placeholder rows (`-`) or pseudo filesystems on odd hosts.
      if (device?.startsWith('/dev/') && mount?.startsWith('/') && !BOOT_MOUNTS.has(mount) && fig.disk_total != null) {
        disks.push({ device, mount, total: fig.disk_total, used: fig.disk_used, pct: fig.disk_pct })
      }
    } else if (parts[0] === 'cg') {
      const current = num(parts[1])
      if (current == null) continue
      containersMem = (containersMem || 0) + Math.max(0, current - (num(parts[2]) || 0))
    }
  }
  const [load1, load5, load15] = load
  if (!cpuCount || load1 == null || !memTotal || memAvailable == null) return null
  const memUsed = Math.max(0, memTotal - memAvailable)
  const deltaCpuPct = computeCpuPctDelta(cpuStat0, cpuStat1)
  const result = {
    cpu_count: cpuCount,
    load1,
    load5,
    load15,
    cpu_pct: deltaCpuPct != null ? deltaCpuPct : Math.round(Math.min(1000, (load1 / cpuCount) * 1000)) / 10,
    mem_total: memTotal,
    mem_used: memUsed,
    mem_pct: Math.round((memUsed / memTotal) * 1000) / 10,
    containers_mem: containersMem,
    ...disk,
  }
  // Optional field: only present when the host reported extra mounts, so the
  // legacy shape (and its tests) stays byte-for-byte unchanged.
  if (disks.length) result.disks = disks
  return result
}
