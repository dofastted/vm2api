import type { ClusterApiNode } from '@/types/panel-cluster'
import type { ClusterMachine } from './model'

const UNKNOWN = { id: 'unknown', name: '未记录' }
const MASTER_KEY = { id: 'master_key', name: '主密钥 API' }

function creatorOption(node?: ClusterApiNode) {
  const creator = node?.created_by
  if (!creator) return UNKNOWN
  if (creator.source === 'master_key') return MASTER_KEY
  const username = creator.username || UNKNOWN.name
  return {
    id: creator.user_id ? `user:${creator.user_id}` : `session:${username}`,
    name: username,
  }
}

export function vpsCreatorKey(node?: ClusterApiNode) {
  return creatorOption(node).id
}

export function machineCreatorLabel(machine: ClusterMachine) {
  return machine.role === 'local' ? '—' : creatorOption(machine.remote).name
}

export function filterMachinesByCreator(
  machines: ClusterMachine[],
  creatorKey?: string
) {
  if (!creatorKey) return machines
  return machines.filter(
    (machine) =>
      machine.role === 'remote' && vpsCreatorKey(machine.remote) === creatorKey
  )
}

export function vpsCreatorOptions(machines: ClusterMachine[]) {
  const byId = new Map<string, ReturnType<typeof creatorOption>>()
  for (const machine of machines) {
    if (machine.role !== 'remote') continue
    const option = creatorOption(machine.remote)
    byId.set(option.id, option)
  }
  const counts = new Map<string, number>()
  for (const { name } of byId.values()) {
    counts.set(name, (counts.get(name) ?? 0) + 1)
  }
  return [...byId.values()]
    .map((option) =>
      (counts.get(option.name) ?? 0) > 1
        ? { ...option, name: `${option.name}（${option.id}）` }
        : option
    )
    .sort((a, b) => a.name.localeCompare(b.name, 'zh-CN'))
}
