import type { ClusterApiNode, ClusterLocalStatus } from '@/types/panel-cluster'
import type { HostStats } from '@/types/panel-overview'
import type { StatusTone } from '@/types/status'
import { GiB, LINK_STATE_TEXT, shortNodeLabel } from '@/features/cluster/model'
import {
  LOCAL_HOST,
  type Machine,
  type MachineJob,
  type MachineKind,
  type MachineUsage,
} from './queries'

const MiB = 1024 ** 2

export type Amount = { total: number; used: number | null }

export type Host = {
  id: string
  name: string
  address: string
  cpu: Amount | null
  memory: Amount | null
  disk: Amount | null
  blocked: string | null
  fix: string | null
}

const FIX_DOCKER =
  '登录这台服务器，运行 systemctl status docker，看看 Docker 装了没有、有没有在运行。'

function amount(
  total: number | null | undefined,
  used: number | null | undefined
): Amount | null {
  return total ? { total, used: used ?? null } : null
}

function resources(
  h: Pick<HostStats, 'cpu_count' | 'cpu_pct' | 'mem_total' | 'mem_used'> | null,
  disk:
    { disk_total?: number | null; disk_used?: number | null } | null | undefined
): Pick<Host, 'cpu' | 'memory' | 'disk'> {
  return {
    cpu: amount(
      h?.cpu_count,
      h?.cpu_pct == null ? null : ((h.cpu_count ?? 0) * h.cpu_pct) / 100
    ),
    memory: amount(h?.mem_total, h?.mem_used),
    disk: amount(disk?.disk_total, disk?.disk_used),
  }
}

export function localHost(
  stats: HostStats | undefined,
  status: ClusterLocalStatus | undefined,
  address: string
): Host {
  const down = status?.docker.ok === false
  return {
    id: LOCAL_HOST,
    name: '本机',
    address,
    ...resources(stats ?? null, status?.disk),
    blocked: down
      ? `Docker 没装或连不上${status.docker.error ? `：${status.docker.error}` : ''}`
      : null,
    fix: down ? FIX_DOCKER : null,
  }
}

export function nodeHost(node: ClusterApiNode): Host {
  const ready = node.link.state === 'ready'
  let blocked: string | null = null
  let fix: string | null = null
  if (node.platform === 'darwin') {
    blocked = 'macOS 原生节点不支持 Docker，不能在这里建机器'
    fix = '换一台 Linux 服务器。'
  } else if (!ready) {
    blocked = `节点断开（${LINK_STATE_TEXT[node.link.state]}）${
      node.link.error ? `：${node.link.error.message}` : ''
    }`
    fix = '检查这台服务器开着没有、网络通不通。在「集群」页可以重新连接。'
  } else if (node.health?.docker.ok === false) {
    blocked = `Docker 没装或连不上${node.health.docker.error ? `：${node.health.docker.error}` : ''}`
    fix = FIX_DOCKER
  }
  const h = ready ? (node.health?.host ?? null) : null
  return {
    id: node.id,
    name: shortNodeLabel(node.label || node.host),
    address: node.host,
    ...resources(h, h),
    blocked,
    fix,
  }
}

type Round = (n: number) => number

const trim = (n: number, round: Round) => String(round(n * 10) / 10)

export function cores(n: number, round: Round = Math.round): string {
  return n > 0 && round(n * 10) === 0 ? '不到 0.1 核' : `${trim(n, round)} 核`
}

export function bytes(n: number, round: Round = Math.round): string {
  if (n >= 100 * GiB) return `${round(n / GiB)} GB`
  if (n >= GiB) return `${trim(n / GiB, round)} GB`
  return n > 0 && round(n / MiB) === 0 ? '不到 1 MB' : `${round(n / MiB)} MB`
}

export function left(a: Amount, unit: number): number | null {
  if (a.used == null) return null
  return Math.floor((Math.max(0, a.total - a.used) / unit) * 10) / 10
}

export function lowLevel(a: Amount): 'low' | 'critical' | null {
  if (a.used == null) return null
  const share = (a.total - a.used) / a.total
  return share < 0.05 ? 'critical' : share < 0.15 ? 'low' : null
}

const tone = (cls: string, text: string): StatusTone => ({
  key: cls,
  cls,
  text,
  label: text,
})

export const SYSTEMS = [
  { id: 'debian-12', name: 'Debian 12', user: 'debian' },
  { id: 'ubuntu-24.04', name: 'Ubuntu 24.04', user: 'ubuntu' },
]

export const LINUX_IMAGES = ['debian:12', 'ubuntu:24.04', 'alpine:3']

export const RESTART = [
  { value: 'unless-stopped', label: '自动重启（在页面上关机后除外）' },
  { value: 'always', label: '总是自动重启' },
  { value: 'on-failure', label: '出错时重启' },
  { value: 'no', label: '不自动重启' },
]

export const nameOf = (m: Machine) => m.name || m.id.slice(0, 12)

const systemOf = (m: Machine) => SYSTEMS.find((s) => s.id === m.os)

export const sourceOf = (m: Machine) =>
  m.kind === 'kvm' ? (systemOf(m)?.name ?? m.os ?? 'KVM') : m.image

export function sshCommand(
  m: Machine,
  usage: MachineUsage | null | undefined,
  address: string
): string | null {
  const user = systemOf(m)?.user
  return m.state === 'running' &&
    usage?.ssh &&
    m.ssh_port &&
    m.machine_id &&
    user
    ? `ssh -p ${m.ssh_port} ${user}@${address} -o HostKeyAlias=${m.machine_id}`
    : null
}

export const isBroken = (m: Machine) =>
  m.kind === 'kvm' && m.state === 'created'

const BOOT_MS = 5 * 60_000

export function machineTone(
  m: Machine,
  usage?: MachineUsage | null,
  now = Date.now()
): StatusTone {
  switch (m.state) {
    case 'running':
      if (usage?.ssh) return tone('ok', '可登录')
      if (usage?.ssh === false) {
        return now - Date.parse(m.started_at ?? '') > BOOT_MS
          ? tone('caution', 'SSH 没响应')
          : tone('caution', '启动中')
      }
      return tone('ok', '运行中')
    case 'exited':
      return [0, 137, 143, null].includes(m.exit_code)
        ? tone('off', '已关机')
        : tone('bad', `异常退出（${m.exit_code}）`)
    case 'restarting':
      return tone('bad', '反复重启')
    case 'created':
      return tone('caution', '没建完')
    case 'paused':
      return tone('caution', '已暂停')
    default:
      return tone('bad', `异常（${m.state}）`)
  }
}

export function uptime(startedAt: string | null, now = Date.now()): string {
  const min = Math.floor((now - Date.parse(startedAt ?? '')) / 60_000)
  if (!Number.isFinite(min)) return '—'
  if (min < 1) return '刚开机'
  if (min < 60) return `${min} 分钟`
  const h = Math.floor(min / 60)
  if (h < 24) return `${h} 小时 ${min % 60} 分`
  return `${Math.floor(h / 24)} 天 ${h % 24} 小时`
}

export function jobOf(jobs: MachineJob[], m: Machine): MachineJob | undefined {
  return jobs.find((j) => j.machine === m.id)
}

export function usageOf(
  data: Record<string, MachineUsage | null> | undefined,
  failed: boolean,
  id: string
): MachineUsage | null | undefined {
  return failed ? null : data?.[id]
}

export const lines = (text: string) =>
  text
    .split('\n')
    .map((l) => l.trim())
    .filter(Boolean)

export function splitCommand(text: string): string[] {
  return [...text.matchAll(/"([^"]*)"|'([^']*)'|(\S+)/g)].map(
    (m) => m[1] ?? m[2] ?? m[3]
  )
}

export type Size = { cpus: number; memory_mb: number; disk_gb?: number }

export const SIZES: Size[] = [
  { cpus: 1, memory_mb: 1024 },
  { cpus: 2, memory_mb: 2048 },
  { cpus: 4, memory_mb: 8192 },
]

export type SizeDraft = {
  preset: string
  cpus: string
  memoryGb: string
  diskGb: string
}

export const sizeKey = (s: Size) => `${s.cpus}-${s.memory_mb}`

export const DEFAULT_SIZE: SizeDraft = {
  preset: sizeKey(SIZES[0]),
  cpus: '',
  memoryGb: '',
  diskGb: '20',
}

export function draftOf(
  m: Pick<Machine, 'cpus' | 'memory' | 'disk_gb'>
): SizeDraft {
  const memoryMb = m.memory && Math.round(m.memory / MiB)
  const preset = SIZES.find(
    (s) => s.cpus === m.cpus && s.memory_mb === memoryMb
  )
  return {
    preset: preset ? sizeKey(preset) : m.cpus || m.memory ? 'custom' : '',
    cpus: m.cpus ? String(m.cpus) : '',
    memoryGb: memoryMb ? String(memoryMb / 1024) : '',
    diskGb: m.disk_gb ? String(m.disk_gb) : '',
  }
}

export function sizeOf(draft: SizeDraft, kind: MachineKind): Size | null {
  const cpus = Number(draft.cpus)
  const memory_mb = Math.round(Number(draft.memoryGb) * 1024)
  const size =
    SIZES.find((s) => sizeKey(s) === draft.preset) ??
    (cpus > 0 && memory_mb > 0 ? { cpus, memory_mb } : null)
  if (!size || kind === 'docker') return size
  const disk_gb = Number(draft.diskGb)
  return disk_gb > 0 ? { ...size, disk_gb } : null
}

const KVM_OVERHEAD_MB = 256

export const hostMemoryMb = (s: Size) =>
  s.memory_mb + (s.disk_gb == null ? 0 : KVM_OVERHEAD_MB)

export function sizeProblem(size: Size, host: Host): string | null {
  if (size.disk_gb != null) {
    if (!Number.isInteger(size.cpus)) return 'KVM 的 CPU 要填整数'
    if (size.memory_mb < 512) return 'KVM 的内存最少 0.5 GB'
    if (!Number.isInteger(size.disk_gb) || size.disk_gb < 5) {
      return '磁盘要填整数，最少 5 GB'
    }
    if (host.disk && size.disk_gb * GiB > host.disk.total) {
      return `这台宿主机只有 ${bytes(host.disk.total)} 磁盘`
    }
  }
  if (host.cpu && size.cpus > host.cpu.total) {
    return `这台宿主机只有 ${cores(host.cpu.total)}`
  }
  if (host.memory && hostMemoryMb(size) * MiB > host.memory.total) {
    return `这台宿主机只有 ${bytes(host.memory.total)} 内存`
  }
  return null
}

export function tightness(size: Size, host: Host): string[] {
  const rest = (a: Amount) => Math.max(0, a.total - (a.used ?? 0))
  const over = (a: Amount | null, need: number): a is Amount =>
    a?.used != null && need > rest(a)
  const out: string[] = []
  const memory = hostMemoryMb(size) * MiB
  if (over(host.memory, memory)) {
    out.push(
      `内存只剩 ${bytes(rest(host.memory), Math.floor)}，这台最多会用 ${bytes(memory)}。内存用完时，机器里的程序可能被系统结束。`
    )
  }
  if (over(host.cpu, size.cpus)) {
    out.push(
      `CPU 只剩 ${cores(rest(host.cpu), Math.floor)}，忙起来会和别的机器抢，变慢。`
    )
  }
  if (size.disk_gb != null && over(host.disk, size.disk_gb * GiB)) {
    out.push(
      `磁盘只剩 ${bytes(rest(host.disk), Math.floor)}，虚拟机写到那么多时会写不进去。`
    )
  }
  return out
}

export const spaced = (name: string) =>
  `${/^[\x21-\x7e]/.test(name) ? ' ' : ''}${name}${/[\x21-\x7e]$/.test(name) ? ' ' : ''}`
