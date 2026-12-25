import type { PluginSlotState } from '@/types/panel-plugins'
import {
  DEGRADATION_LABEL,
  degradationKey,
  type DegradationKey,
} from '@/features/vm/openai-degradation-state'

/** 槽位在 /plugins 表里的分组；受限优先于降级状态（被动 normal 不会解除受限）。 */
export type SlotGroup = DegradationKey
export type SlotFilter = 'all' | SlotGroup

export const SLOT_FILTERS: { value: SlotFilter; label: string }[] = [
  { value: 'all', label: '全部' },
  { value: 'restricted', label: DEGRADATION_LABEL.restricted },
  { value: 'degraded', label: DEGRADATION_LABEL.degraded },
  { value: 'unknown', label: DEGRADATION_LABEL.unknown },
  { value: 'normal', label: DEGRADATION_LABEL.normal },
]

const GROUP_RANK: Record<SlotGroup, number> = {
  restricted: 0,
  degraded: 1,
  unknown: 2,
  normal: 3,
}

export function slotGroup(slot: PluginSlotState): SlotGroup {
  return degradationKey(slot)
}

/** 受限、降级排前，其次未探测、正常；同组内信号多的在前，再按槽位 id。 */
export function sortSlots(slots: PluginSlotState[]): PluginSlotState[] {
  return [...slots].sort(
    (a, b) =>
      GROUP_RANK[slotGroup(a)] - GROUP_RANK[slotGroup(b)] ||
      b.consecutive_degraded - a.consecutive_degraded ||
      a.vm_id.localeCompare(b.vm_id)
  )
}

export function filterSlots(
  slots: PluginSlotState[],
  filter: SlotFilter
): PluginSlotState[] {
  const sorted = sortSlots(slots)
  return filter === 'all'
    ? sorted
    : sorted.filter((s) => slotGroup(s) === filter)
}

export function countSlotGroups(
  slots: PluginSlotState[]
): Record<SlotFilter, number> {
  const out: Record<SlotFilter, number> = {
    all: slots.length,
    restricted: 0,
    degraded: 0,
    unknown: 0,
    normal: 0,
  }
  for (const s of slots) out[slotGroup(s)] += 1
  return out
}

/** 没在运行时的状态文字；运行中返回 null。 */
export function vmStateLabel(slot: PluginSlotState): string | null {
  if (slot.vm_status === 'running') return null
  if (slot.vm_status === 'paused') return '已暂停'
  return slot.vm_status === 'stopped' ? '已停止' : slot.vm_status
}

export function weightLabel(slot: PluginSlotState): string {
  return slot.schedule_level != null ? `L${slot.schedule_level}` : 'auto'
}

export function proxyLabel(slot: PluginSlotState): string {
  if (!slot.proxy_host) return slot.proxy_id || '未绑定'
  const base = slot.proxy_port
    ? `${slot.proxy_host}:${slot.proxy_port}`
    : slot.proxy_host
  return slot.proxy_label ? `${base} (${slot.proxy_label})` : base
}

export const INTERVAL_PRESETS = [
  { value: '300', label: '5 分钟' },
  { value: '900', label: '15 分钟' },
  { value: '1800', label: '30 分钟' },
  { value: '3600', label: '60 分钟' },
] as const

export type IntervalChoice =
  (typeof INTERVAL_PRESETS)[number]['value'] | 'custom'

export function intervalChoice(sec: number): IntervalChoice {
  return (
    INTERVAL_PRESETS.find((p) => Number(p.value) === sec)?.value ?? 'custom'
  )
}

export const MIN_INTERVAL_SEC = 60
export const MAX_INTERVAL_SEC = 86_400

/** 自定义间隔校验：60–86400 的整数秒，返回错误文案或 null。 */
export function intervalError(raw: string): string | null {
  const n = Number(raw)
  if (!raw.trim() || !Number.isInteger(n)) return '请输入整数秒'
  if (n < MIN_INTERVAL_SEC || n > MAX_INTERVAL_SEC) {
    return `范围 ${MIN_INTERVAL_SEC}–${MAX_INTERVAL_SEC} 秒`
  }
  return null
}

export function fmtIntervalSec(sec: number): string {
  if (sec % 3600 === 0) return `${sec / 3600} 小时`
  if (sec % 60 === 0) return `${sec / 60} 分钟`
  return `${sec} 秒`
}
