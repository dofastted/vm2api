import type { ClusterApiNode } from '@/types/panel-cluster'
import type { Vm } from '@/types/panel-vm'
import { api } from '@/lib/api'
import { accountUsable, vmCredDead } from '@/lib/vm-status'
import { geminiResource } from '@/features/import/gemini-operations'
import { isActiveVmPointer } from '@/features/vm/active-vm'
import {
  clearVmRestriction,
  restrictionTitle,
} from '@/features/vm/clear-restriction'
import {
  nodeGoneOf,
  vmDeletePath,
  type NodeGone,
  type VmDeleteResult,
} from '@/features/vm/delete-vm'
import { resetNotice } from '@/features/vm/lifecycle/start-and-reset'
import { vmSchedulableProps } from '@/features/vm/schedulable-switch'

export type VmBatchAction =
  'recover' | 'enable' | 'disable' | 'reset' | 'delete'

export type VmBatchResetMode = 'keep' | 'traits'

export type VmBatchPartition = {
  eligible: Vm[]
  skipped: { vm: Vm; reason: string }[]
}

export function partitionBatchTargets(
  action: VmBatchAction,
  selected: readonly Vm[]
): VmBatchPartition {
  const eligible: Vm[] = []
  const skipped: { vm: Vm; reason: string }[] = []
  for (const vm of selected) {
    if (action === 'recover') {
      if (restrictionTitle(vm) != null) eligible.push(vm)
      else skipped.push({ vm, reason: '当前无冷却或熔断' })
      continue
    }
    if (action === 'enable') {
      if (vm.gemini?.auth_state === 'disabled') {
        skipped.push({ vm, reason: 'Gemini 环境已停用' })
      } else if (vmSchedulableProps(vm).schedulable) {
        skipped.push({ vm, reason: '已开启调度' })
      } else {
        eligible.push(vm)
      }
      continue
    }
    if (action === 'disable') {
      if (vm.gemini?.auth_state === 'disabled') {
        skipped.push({ vm, reason: 'Gemini 环境已停用' })
      } else if (!vmSchedulableProps(vm).schedulable) {
        skipped.push({ vm, reason: '已关闭调度' })
      } else {
        eligible.push(vm)
      }
      continue
    }
    if (action === 'reset') {
      if (vm.gemini) {
        skipped.push({ vm, reason: 'Gemini 宿主环境不支持重置槽位' })
      } else {
        eligible.push(vm)
      }
      continue
    }
    eligible.push(vm)
  }
  return { eligible, skipped }
}

export type VmBatchActiveDeletePlan =
  | { kind: 'normal' }
  | { kind: 'sole_active'; activeVm: Vm }
  | { kind: 'switch'; activeVm: Vm; replacement: Vm }
  | { kind: 'blocked'; activeVm: Vm }

function slotProcessUp(vm: Vm): boolean {
  const s = String(vm.status || '').toLowerCase()
  if (s === 'stopped' || s === 'dead' || s === 'disabled') return false
  if (!vm.has_token) return false
  return s === 'running' || s === 'ok' || !s
}

export function planBatchDeleteActiveVm(
  targets: readonly Vm[],
  allNormalVms: readonly Vm[]
): VmBatchActiveDeletePlan {
  const normalTargets = targets.filter((vm) => !vm.gemini)
  const activeVm = normalTargets.find((vm) => isActiveVmPointer(vm))
  if (!activeVm) return { kind: 'normal' }

  const deletingIds = new Set(normalTargets.map((vm) => vm.id))
  const remaining = allNormalVms.filter(
    (vm) => !vm.gemini && !deletingIds.has(vm.id)
  )
  if (!remaining.length) return { kind: 'sole_active', activeVm }

  const candidates = remaining.filter(
    (vm) => vm.schedulable !== false && accountUsable(vm)
  )
  if (!candidates.length) return { kind: 'blocked', activeVm }

  const replacement = candidates.slice().sort((a, b) => {
    const score = (vm: Vm) => {
      let s = 0
      if (slotProcessUp(vm)) s += 4
      if (vm.schedule_state === 'on') s += 2
      return s
    }
    const d = score(b) - score(a)
    if (d) return d
    return String(a.id).localeCompare(String(b.id))
  })[0]

  return { kind: 'switch', activeVm, replacement }
}

export function orderBatchDeleteTargets(
  targets: readonly Vm[],
  activePlan: VmBatchActiveDeletePlan
): Vm[] {
  if (activePlan.kind !== 'sole_active') return [...targets]
  const rest = targets.filter((vm) => vm.id !== activePlan.activeVm.id)
  return [...rest, activePlan.activeVm]
}

export function nodeGoneMapForTargets(
  targets: readonly Vm[],
  nodes: ClusterApiNode[] | undefined
): Map<string, NodeGone> {
  const map = new Map<string, NodeGone>()
  if (!nodes?.length) return map
  for (const vm of targets) {
    if (vm.gemini || !vm.node_id) continue
    const gone = nodeGoneOf(vm, nodes)
    if (gone) map.set(vm.id, gone)
  }
  return map
}

export function quickSelectIds(
  visible: readonly Vm[],
  kind: 'restricted' | 'dead'
): string[] {
  if (kind === 'restricted') {
    return visible
      .filter((vm) => restrictionTitle(vm) != null)
      .map((vm) => vm.id)
  }
  return visible.filter((vm) => vmCredDead(vm)).map((vm) => vm.id)
}

export function batchConfirmPhrase(
  action: VmBatchAction,
  count: number
): string | null {
  if (action === 'delete') return `DELETE ${count}`
  if (action === 'reset') return `RESET ${count}`
  return null
}

export function matchesBatchConfirmPhrase(
  action: VmBatchAction,
  count: number,
  input: string
): boolean {
  const expected = batchConfirmPhrase(action, count)
  if (!expected) return true
  return input.trim().toUpperCase().replace(/\s+/g, ' ') === expected
}

export type VmBatchItemStatus = 'succeeded' | 'failed' | 'skipped' | 'cancelled'

export type VmBatchItemOutcome = {
  id: string
  name?: string
  status: VmBatchItemStatus
  warning?: string
  error?: string
}

export type VmBatchProgress = {
  total: number
  completed: number
  currentId: string | null
  outcomes: VmBatchItemOutcome[]
}

export type VmBatchExecutor = {
  recover: (vm: Vm) => Promise<void>
  setSchedulable: (vm: Vm, schedulable: boolean) => Promise<void>
  reset: (vm: Vm, mode: VmBatchResetMode) => Promise<unknown>
  activate: (vmId: string) => Promise<unknown>
  remove: (vm: Vm, force: boolean) => Promise<VmDeleteResult>
}

export const defaultVmBatchExecutor: VmBatchExecutor = {
  recover: (vm) => clearVmRestriction(vm),
  setSchedulable: (vm, schedulable) =>
    api(
      vm.gemini
        ? `${geminiResource(vm.id)}/schedulable`
        : `/api/panel/vms/${encodeURIComponent(vm.id)}/schedulable`,
      {
        method: 'POST',
        body: JSON.stringify({ schedulable }),
      }
    ).then(() => undefined),
  reset: (vm, mode) =>
    api(`/api/panel/vms/${encodeURIComponent(vm.id)}/reset`, {
      method: 'POST',
      body: JSON.stringify({ mode }),
    }),
  activate: (vmId) =>
    api(`/api/panel/vms/${encodeURIComponent(vmId)}/activate`, {
      method: 'POST',
    }),
  remove: (vm, force) =>
    vm.gemini
      ? api<VmDeleteResult>(geminiResource(vm.id), { method: 'DELETE' })
      : api<VmDeleteResult>(vmDeletePath(vm.id, force), { method: 'DELETE' }),
}

function errorMessageOf(err: unknown): string {
  if (err instanceof Error && err.message) return err.message
  return String(err || '操作失败')
}

function deleteWarningOf(
  result: VmDeleteResult | undefined
): string | undefined {
  if (!result) return undefined
  const notes = [
    result.reclaim_pending &&
      'CRAG 绑定额度待回收确认；旧订阅需先启用槽位回收。',
    result.remote_teardown === 'skipped' &&
      '节点不可达，节点上的容器没有清理。',
  ].filter(Boolean)
  return notes.length ? notes.join(' ') : undefined
}

export async function runVmBatchOperation(opts: {
  action: VmBatchAction
  targets: readonly Vm[]
  resetMode?: VmBatchResetMode
  activePlan?: VmBatchActiveDeletePlan
  forceNodeGone?: boolean
  goneIds?: ReadonlySet<string>
  shouldStop?: () => boolean
  onProgress?: (progress: VmBatchProgress) => void
  executor?: VmBatchExecutor
}): Promise<VmBatchProgress> {
  const {
    action,
    resetMode = 'keep',
    activePlan = { kind: 'normal' },
    forceNodeGone = false,
    goneIds,
    shouldStop = () => false,
    onProgress,
    executor = defaultVmBatchExecutor,
  } = opts

  const queue =
    action === 'delete'
      ? orderBatchDeleteTargets(opts.targets, activePlan)
      : [...opts.targets]
  const total = queue.length
  const outcomes: VmBatchItemOutcome[] = []
  let completed = 0

  const emit = (currentId: string | null) => {
    onProgress?.({
      total,
      completed,
      currentId,
      outcomes: outcomes.slice(),
    })
  }

  emit(queue[0]?.id ?? null)

  if (action === 'delete' && activePlan.kind === 'switch') {
    try {
      await executor.activate(activePlan.replacement.id)
    } catch (err) {
      const reason = `切换活跃槽到 ${activePlan.replacement.id} 失败：${errorMessageOf(err)}`
      for (const vm of queue) {
        outcomes.push({
          id: vm.id,
          name: vm.name,
          status: 'failed',
          error: reason,
        })
      }
      completed = total
      emit(null)
      return { total, completed, currentId: null, outcomes }
    }
  }

  const runOne = async (vm: Vm): Promise<VmBatchItemOutcome> => {
    try {
      if (action === 'recover') {
        await executor.recover(vm)
        return { id: vm.id, name: vm.name, status: 'succeeded' }
      }
      if (action === 'enable' || action === 'disable') {
        await executor.setSchedulable(vm, action === 'enable')
        return { id: vm.id, name: vm.name, status: 'succeeded' }
      }
      if (action === 'reset') {
        const data = await executor.reset(vm, resetMode)
        const notice = resetNotice(resetMode, vm.id, data)
        return {
          id: vm.id,
          name: vm.name,
          status: 'succeeded',
          warning: notice.level === 'warning' ? notice.message : undefined,
        }
      }
      const force = Boolean(forceNodeGone && !vm.gemini && goneIds?.has(vm.id))
      const res = await executor.remove(vm, force)
      return {
        id: vm.id,
        name: vm.name,
        status: 'succeeded',
        warning: deleteWarningOf(res),
      }
    } catch (err) {
      return {
        id: vm.id,
        name: vm.name,
        status: 'failed',
        error: errorMessageOf(err),
      }
    }
  }

  const concurrency = action === 'reset' || action === 'delete' ? 1 : 3
  let cursor = 0

  const worker = async () => {
    while (cursor < queue.length) {
      const idx = cursor
      cursor += 1
      const vm = queue[idx]
      if (shouldStop()) {
        outcomes[idx] = { id: vm.id, name: vm.name, status: 'cancelled' }
        completed += 1
        emit(null)
        continue
      }
      emit(vm.id)
      const outcome = await runOne(vm)
      outcomes[idx] = outcome
      completed += 1
      const nextPending = queue[cursor]?.id ?? null
      emit(shouldStop() ? null : nextPending)
    }
  }

  const workers = Array.from(
    { length: Math.min(concurrency, Math.max(1, queue.length)) },
    () => worker()
  )
  await Promise.all(workers)

  const finalOutcomes = outcomes.filter(Boolean)
  const finalProgress: VmBatchProgress = {
    total,
    completed,
    currentId: null,
    outcomes: finalOutcomes,
  }
  emit(null)
  return finalProgress
}

export type VmBatchSummaryCounts = {
  succeeded: number
  warned: number
  failed: number
  cancelled: number
}

export function summarizeBatchOutcomes(
  outcomes: readonly VmBatchItemOutcome[]
): VmBatchSummaryCounts {
  let succeeded = 0
  let warned = 0
  let failed = 0
  let cancelled = 0
  for (const item of outcomes) {
    if (item.status === 'succeeded') {
      succeeded += 1
      if (item.warning) warned += 1
    } else if (item.status === 'failed') {
      failed += 1
    } else if (item.status === 'cancelled') {
      cancelled += 1
    }
  }
  return { succeeded, warned, failed, cancelled }
}
