import type {
  ClusterApiNode,
  ClusterDisk,
  ClusterLocalStatus,
  HostMemoryPressure,
  NodeHostStats,
} from '@/types/panel-cluster'
import type { HostStats } from '@/types/panel-overview'
import type { PoolAvailabilityState } from '@/types/panel-pools'
import type { Vm } from '@/types/panel-vm'
import type { StatusTone } from '@/types/status'
import { isHostRuntimeVm } from '@/lib/vm-kind'
import {
  availabilityStateOf,
  claudeTier,
  isRestrictedSchedule,
  poolStatus,
  restrictionBadgeText,
} from '@/lib/vm-status'

export const LINK_SLOW_MS = 800

const MiB = 1024 ** 2
export const GiB = 1024 ** 3
export const KVM_OVERHEAD_BYTES = 150 * MiB
export const NEW_SLOT_MEMORY_BYTES = 2 * GiB
export const NEW_SLOT_QUOTA_BYTES = NEW_SLOT_MEMORY_BYTES + KVM_OVERHEAD_BYTES

export const LOCAL_MACHINE_NAME = '本机 VPS'

export type ClusterLink = 'ok' | 'caution' | 'bad' | 'none'

export const LINK_TONE: Record<ClusterLink, StatusTone> = {
  ok: { key: 'ok', cls: 'ok', text: '正常', label: '正常' },
  caution: { key: 'caution', cls: 'caution', text: '很慢', label: '很慢' },
  bad: { key: 'bad', cls: 'bad', text: '连不上', label: '连不上' },
  none: { key: 'none', cls: 'none', text: '未接入', label: '未接入' },
}

export const LINK_STATE_TEXT: Record<ClusterApiNode['link']['state'], string> =
  {
    idle: '未启动',
    connecting: '连接中',
    ready: '已连接',
    backoff: '重连等待',
    error: '已停止',
  }

export function isLiveLink(link: ClusterLink): boolean {
  return link === 'ok' || link === 'caution'
}

export function shortNodeLabel(label: string): string {
  const short = label.replace(/\s*\d{1,3}(?:\.\d{1,3}){3}$/, '').trim()
  return short || label
}

export function nodeLatencies(node: ClusterApiNode): {
  direct: number | null
  ssh: number | null
} {
  if (node.link.state !== 'ready') return { direct: null, ssh: null }
  const dl = node.direct_link
  return {
    direct: dl?.state === 'ok' ? (dl.latency_ms ?? null) : null,
    ssh: node.health?.latency_ms ?? null,
  }
}

export function remoteLink(node: ClusterApiNode): ClusterLink {
  const state = node.link.state
  if (state === 'backoff' || state === 'error') return 'bad'
  if (state !== 'ready') return 'none'
  if (node.direct_link?.state === 'down') return 'caution'
  const { direct, ssh } = nodeLatencies(node)
  const worst = Math.max(direct ?? 0, ssh ?? 0)
  return worst > LINK_SLOW_MS ? 'caution' : 'ok'
}

export function remoteLinkTone(node: ClusterApiNode): StatusTone {
  const link = remoteLink(node)
  const state = node.link.state
  let text = LINK_TONE[link].text
  if (state === 'backoff') text = '连不上，重连中'
  else if (state === 'error') text = '连不上'
  else if (state !== 'ready') text = LINK_STATE_TEXT[state] || state
  else if (node.direct_link?.state === 'down') text = '直连断了，走 SSH'
  return { ...LINK_TONE[link], text, label: text }
}

export function nodeReachable(node: ClusterApiNode): boolean {
  return node.link.state === 'ready' || node.direct_link?.state === 'ok'
}

export function removeNodeHint(m: ClusterMachine): string {
  const n = m.slots.length
  if (!n) return '断开 SSH、删除本地凭证与 Docker 桥；远端容器保持运行'
  if (!m.remote || nodeReachable(m.remote)) {
    return `这台上还有 ${n} 个槽，先删掉或挪走才能移除`
  }
  return `这台上还有 ${n} 个槽。节点连不上时，删除槽位可勾选「节点不可达」只删面板记录，删完再移除`
}

export function linkLatencyText(node: ClusterApiNode): string {
  if (node.link.state !== 'ready') {
    return node.link.error?.message || LINK_STATE_TEXT[node.link.state] || '—'
  }
  const { direct, ssh } = nodeLatencies(node)
  const parts: string[] = []
  const dl = node.direct_link
  if (dl) {
    if (dl.state === 'ok')
      parts.push(direct != null ? `直连 ${direct}ms` : '直连')
    else if (dl.state === 'down') parts.push('直连断开')
    else parts.push('直连待检查')
  }
  parts.push(ssh != null ? `SSH ${ssh}ms` : 'SSH')
  return parts.join(' · ')
}

export function directLinkText(link: ClusterApiNode['direct_link']): string {
  if (!link) return '未启用'
  if (link.state === 'pending') return '等待检查'
  if (link.state === 'ok') {
    return `直连中${link.latency_ms != null ? ` · ${link.latency_ms}ms` : ''}`
  }
  return `已退回 SSH${link.error ? `（${link.error}）` : ''}`
}

export function memoryBytes(raw: unknown): number | null {
  const m = String(raw ?? '')
    .trim()
    .toLowerCase()
    .match(/^(\d+(?:\.\d+)?)\s*([gm])?b?$/)
  if (!m) return null
  const n = Number(m[1])
  return m[2] === 'g' ? n * GiB : n * MiB
}

export function slotQuotaBytes(vm: Vm): number {
  if (isHostRuntimeVm(vm)) return 0
  const mem = memoryBytes(vm.machine?.memory) ?? 512 * MiB
  return mem + (vm.runtime_type === 'kvm' ? KVM_OVERHEAD_BYTES : 0)
}

export type MachineCapacity = {
  total: number
  used: number
  quota: number
  reserve: number | null
  free: number | null
  fit: number | null
}

export function machineCapacity(input: {
  total: number
  used: number
  slotsActual: number | null | undefined
  quota: number
}): MachineCapacity {
  const { total, used, quota } = input
  const reserve =
    input.slotsActual == null ? null : Math.max(0, used - input.slotsActual)
  const free = reserve == null ? null : Math.max(0, total - reserve - quota)
  return {
    total,
    used,
    quota,
    reserve,
    free,
    fit: free == null ? null : Math.floor(free / NEW_SLOT_QUOTA_BYTES),
  }
}

export type SlotBucket = PoolAvailabilityState

export function slotBucket(vm: Vm): SlotBucket {
  return availabilityStateOf(vm)
}

export function slotStatusTone(vm: Vm): StatusTone {
  const tone = poolStatus(vm)
  if (availabilityStateOf(vm) === 'available') {
    if (isRestrictedSchedule(vm)) {
      const reason = restrictionBadgeText(vm) || tone.text
      const text = `可用 · 受限（${reason}）`
      return {
        ...tone,
        cls: tone.cls === 'ok' ? 'caution' : tone.cls,
        text,
        label: text,
      }
    }
    return { ...tone, cls: 'ok', text: '可用', label: '可用' }
  }
  return tone
}

const TIER_ORDER: Record<string, number> = { max: 0, pro: 1 }

export function sortSlots(vms: Vm[]): Vm[] {
  return [...vms].sort((a, b) => {
    const ta = TIER_ORDER[claudeTier(a).key] ?? 2
    const tb = TIER_ORDER[claudeTier(b).key] ?? 2
    if (ta !== tb) return ta - tb
    return String(a.name || a.id).localeCompare(String(b.name || b.id), 'en', {
      numeric: true,
      sensitivity: 'base',
    })
  })
}

export function tierSummary(vms: Vm[]): string {
  const counts = new Map<string, number>()
  for (const vm of vms) {
    const label = claudeTier(vm).label || '—'
    counts.set(label, (counts.get(label) || 0) + 1)
  }
  if (!counts.size) return '空'
  return [...counts.entries()]
    .sort(
      ([a], [b]) =>
        (TIER_ORDER[a.toLowerCase().split(' ')[0]] ?? 2) -
        (TIER_ORDER[b.toLowerCase().split(' ')[0]] ?? 2)
    )
    .map(([label, n]) => `${n} ${label}`)
    .join(' · ')
}

export type Meter = { pct: number; used: number; total: number }

export type ClusterMachine = {
  id: string
  role: 'local' | 'remote'
  name: string
  address: string
  link: ClusterLink
  tone: StatusTone
  linkSub: string
  cpu: {
    pct: number
    cores: number
    load: [number, number | null, number | null]
  } | null
  mem: Meter | null
  memPressure: HostMemoryPressure | null
  disk: Meter | null
  disks?: ClusterDisk[]
  slots: Vm[]
  capacity: MachineCapacity | null
  todayUsd: number
  remote?: ClusterApiNode
}

function pressureOf(
  p: HostMemoryPressure | null | undefined
): HostMemoryPressure | null {
  return p && p.level !== 'ok' ? p : null
}

function todayOf(vms: Vm[]): number {
  return vms.reduce((sum, vm) => sum + (Number(vm.today_cost) || 0), 0)
}

function diskMeter(
  d:
    | {
        disk_total?: number | null
        disk_used?: number | null
        disk_pct?: number | null
      }
    | null
    | undefined
): Meter | null {
  if (!d || d.disk_total == null || d.disk_used == null || d.disk_pct == null) {
    return null
  }
  return { pct: d.disk_pct, used: d.disk_used, total: d.disk_total }
}

function hostCpu(h: HostStats | NodeHostStats): ClusterMachine['cpu'] {
  return {
    pct: Number(h.cpu_pct) || 0,
    cores: Number(h.cpu_count) || 0,
    load: [Number(h.load1) || 0, h.load5 ?? null, h.load15 ?? null],
  }
}

export function buildLocalMachine(input: {
  hostname: string
  vms: Vm[]
  host: HostStats | undefined
  status: ClusterLocalStatus | undefined
  available: boolean
}): ClusterMachine {
  const slots = sortSlots(input.vms.filter((vm) => !vm.node_id))
  const h = input.available ? input.host : undefined
  const memTotal = Number(h?.mem_total) || 0
  const memUsed = Number(h?.mem_used) || 0
  const link: ClusterLink = input.available ? 'ok' : 'none'
  const text = input.available ? '控制面所在' : '读不到'
  return {
    id: 'local',
    role: 'local',
    name: LOCAL_MACHINE_NAME,
    address: input.status?.nat.public_ip || input.hostname,
    link,
    tone: { ...LINK_TONE[link], text, label: text },
    linkSub: '本机',
    cpu: h ? hostCpu(h) : null,
    mem:
      h && memTotal
        ? { pct: Number(h.mem_pct) || 0, used: memUsed, total: memTotal }
        : null,
    memPressure: pressureOf(h?.memory_pressure),
    disk: diskMeter(input.status?.disk),
    disks: input.status?.disks,
    slots,
    capacity: memTotal
      ? machineCapacity({
          total: memTotal,
          used: memUsed,
          slotsActual: input.status?.docker.slots_mem,
          quota: slots.reduce((sum, vm) => sum + slotQuotaBytes(vm), 0),
        })
      : null,
    todayUsd: todayOf(slots),
  }
}

export function buildRemoteMachine(
  node: ClusterApiNode,
  vms: Vm[]
): ClusterMachine {
  const link = remoteLink(node)
  const live = isLiveLink(link)
  const slots = sortSlots(vms.filter((vm) => vm.node_id === node.id))
  const h = live ? node.health?.host : null
  return {
    id: node.id,
    role: 'remote',
    name: shortNodeLabel(node.label || node.host),
    address: node.port === 22 ? node.host : `${node.host}:${node.port}`,
    link,
    tone: remoteLinkTone(node),
    linkSub: linkLatencyText(node),
    cpu: h ? hostCpu(h) : null,
    mem: h ? { pct: h.mem_pct, used: h.mem_used, total: h.mem_total } : null,
    memPressure: live ? pressureOf(node.memory_pressure) : null,
    disk: diskMeter(h),
    disks: h?.disks,
    slots,
    capacity: h
      ? machineCapacity({
          total: h.mem_total,
          used: h.mem_used,
          slotsActual: h.containers_mem,
          quota: slots.reduce((sum, vm) => sum + slotQuotaBytes(vm), 0),
        })
      : null,
    todayUsd: todayOf(slots),
    remote: node,
  }
}

export function buildMachines(input: {
  hostname: string
  vms: Vm[]
  nodes: ClusterApiNode[]
  host: HostStats | undefined
  status: ClusterLocalStatus | undefined
  available: boolean
}): ClusterMachine[] {
  const local = buildLocalMachine(input)
  const remotes = input.nodes
    .map((node) => buildRemoteMachine(node, input.vms))
    .sort(
      (a, b) =>
        b.slots.length - a.slots.length ||
        a.name.localeCompare(b.name, 'zh-Hans-CN', { numeric: true })
    )
  return [local, ...remotes]
}

export type ClusterSummary = {
  machines: number
  online: number
  offline: number
  slots: number
  available: number
  unavailable: number
  fit: number | null
  fitBy: { name: string; fit: number }[]
}

export function clusterSummary(machines: ClusterMachine[]): ClusterSummary {
  const all = machines.flatMap((m) => m.slots)
  const buckets = { available: 0, unavailable: 0 }
  for (const vm of all) buckets[slotBucket(vm)] += 1
  const fits = machines.filter((m) => m.capacity?.fit != null)
  return {
    machines: machines.length,
    online: machines.filter((m) => isLiveLink(m.link)).length,
    offline: machines.filter((m) => m.link === 'bad').length,
    slots: all.length,
    ...buckets,
    fit: fits.length
      ? fits.reduce((sum, m) => sum + (m.capacity?.fit || 0), 0)
      : null,
    fitBy: fits
      .filter((m) => (m.capacity?.fit || 0) > 0)
      .map((m) => ({ name: m.name, fit: m.capacity?.fit || 0 })),
  }
}

export function gib(bytes: number | null | undefined, digits = 1): string {
  if (bytes == null || !Number.isFinite(bytes)) return '—'
  return (bytes / GiB).toFixed(digits)
}

export function gibFloor(bytes: number | null | undefined): string {
  if (bytes == null || !Number.isFinite(bytes)) return '—'
  return (Math.floor((bytes / GiB) * 10) / 10).toFixed(1)
}

export function meterColor(pct: number): string {
  if (pct >= 100) return 'var(--status-bad)'
  if (pct >= 95) return 'var(--status-warn)'
  if (pct >= 85) return 'var(--status-caution)'
  return 'var(--status-ok)'
}

export const HOT_PCT = 85

export function capacityTitle(m: ClusterMachine): string | undefined {
  const c = m.capacity
  if (!c) return undefined
  const slot = `一台 2G 槽按 ${gib(NEW_SLOT_QUOTA_BYTES, 2)}G 算（虚拟机 2G + qemu 实测约 0.15G）`
  if (c.reserve == null) {
    return `槽用满 ${gib(c.quota)}G / 共 ${gib(c.total)}G；槽此刻实际用了多少没读到，算不出余量`
  }
  return `共 ${gib(c.total)}G − 系统 ${gib(c.reserve)}G − 槽用满 ${gib(c.quota)}G = 剩 ${gibFloor(c.free)}G；${slot}。此刻实际已用 ${gib(c.used)}G`
}
