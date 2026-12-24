import type { PanelRole } from '@/types/panel-auth'

export type VmBatchSelection = {
  selectedIds: ReadonlySet<string>
  onToggle: (id: string, shiftKey?: boolean) => void
  onToggleMany?: (ids: string[], selected: boolean) => void
}

export type VmBatchPermissions = {
  recover: boolean
  schedule: boolean
  reset: boolean
  delete: boolean
}

/** 对齐后端 `vm2-panel/src/acl.rs`：admin 全权；super / user 仅可清冷却/熔断与启停调度。 */
export function batchActionPermissions(
  role: PanelRole | string | null | undefined
): VmBatchPermissions {
  if (role === 'admin') {
    return { recover: true, schedule: true, reset: true, delete: true }
  }
  if (role === 'super' || role === 'user') {
    return { recover: true, schedule: true, reset: false, delete: false }
  }
  return { recover: false, schedule: false, reset: false, delete: false }
}

export function canUseVmBatch(
  role: PanelRole | string | null | undefined
): boolean {
  const p = batchActionPermissions(role)
  return p.recover || p.schedule || p.reset || p.delete
}

/** 支持普通单选切换与 Shift+点击区间连选。 */
export function toggleRangeSelection(
  orderedIds: readonly string[],
  current: ReadonlySet<string>,
  clickedId: string,
  anchorId: string | null,
  shiftKey = false
): Set<string> {
  const next = new Set(current)
  if (shiftKey && anchorId) {
    const from = orderedIds.indexOf(anchorId)
    const to = orderedIds.indexOf(clickedId)
    if (from >= 0 && to >= 0) {
      const targetChecked = !current.has(clickedId)
      const [start, end] = from <= to ? [from, to] : [to, from]
      for (let i = start; i <= end; i += 1) {
        if (targetChecked) next.add(orderedIds[i])
        else next.delete(orderedIds[i])
      }
      return next
    }
  }
  if (next.has(clickedId)) next.delete(clickedId)
  else next.add(clickedId)
  return next
}
