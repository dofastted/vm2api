import type { Vm } from '@/types/panel-vm'
import { expiresAtToMs } from '@/lib/fable-status'
import { restrictionUntilOf } from '@/lib/vm-status'
import { degradationOnly, slotReason } from '@/features/vm/vm-brief-model'
import { needsAttention, vmListState } from '@/features/vm/vm-rack-model'

export type TodoLists = {
  /** 不可用，且要人处理。 */
  todo: Vm[]
  /** 受限，多数会自己恢复；先恢复的在前。 */
  waiting: Vm[]
  /** 自己关掉的台数。 */
  manual: number
  normal: number
}

/** 待办页和底部导航的数量都从这里取。 */
export function todoLists(vms: readonly Vm[]): TodoLists {
  const out: TodoLists = { todo: [], waiting: [], manual: 0, normal: 0 }
  for (const vm of vms) {
    const state = vmListState(vm)
    if (state === 'normal') out.normal += 1
    else if (state === 'restricted') out.waiting.push(vm)
    else if (needsAttention(vm)) out.todo.push(vm)
    else out.manual += 1
  }
  const until = (vm: Vm) => expiresAtToMs(restrictionUntilOf(vm)) || Infinity
  out.waiting.sort((a, b) => {
    const x = until(a)
    const y = until(b)
    return x === y ? 0 : x - y
  })
  return out
}

/** 「等待恢复」的一行：左边写原因，右边写什么时候好。 */
export function waitingLine(
  vm: Vm,
  now: number
): { why: string; when: string | null } {
  const reason = slotReason(vm, now)
  if (degradationOnly(vm)) {
    return {
      why: '模型降级',
      when: reason.includes('仍在接单') ? '仍在接单' : null,
    }
  }
  const at = reason.lastIndexOf(' · ')
  const when = reason.slice(at + 3)
  return at > 0 && /后(恢复|复测)$/.test(when)
    ? { why: reason.slice(0, at), when }
    : { why: reason, when: null }
}
