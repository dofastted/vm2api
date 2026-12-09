import type { ClusterApiNode } from '@/types/panel-cluster'
import { describe, expect, it } from 'vitest'
import {
  filterMachinesByCreator,
  machineCreatorLabel,
  vpsCreatorKey,
  vpsCreatorOptions,
} from './creator-filter'
import type { ClusterMachine } from './model'
import { clusterNodesQueryOptions } from './queries'

function node(id: string, created_by?: ClusterApiNode['created_by']) {
  return { id, created_by } as ClusterApiNode
}

function machine(remote?: ClusterApiNode) {
  return {
    id: remote?.id || 'local',
    role: remote ? 'remote' : 'local',
    remote,
  } as ClusterMachine
}

describe('VPS creator filter', () => {
  const alice = node('alpha', {
    source: 'session',
    user_id: 'alice-id',
    username: 'Alice',
  })
  const bob = node('beta', {
    source: 'session',
    user_id: 'bob-id',
    username: 'Bob',
  })
  const recycled = node('new-account', {
    source: 'session',
    user_id: 'alice-new-id',
    username: 'Alice',
  })
  const master = node('automated', {
    source: 'master_key',
    user_id: null,
    username: null,
  })
  const legacy = node('legacy', null)
  const local = machine()
  const machines = [
    local,
    machine(alice),
    machine(bob),
    machine(recycled),
    machine(master),
    machine(legacy),
  ]

  it('filters by account ID and offers separate legacy and master-key choices', () => {
    expect(filterMachinesByCreator(machines, undefined)).toBe(machines)
    expect(
      filterMachinesByCreator(machines, vpsCreatorKey(alice)).map((m) => m.id)
    ).toEqual(['alpha'])
    expect(
      filterMachinesByCreator(machines, vpsCreatorKey(legacy)).map((m) => m.id)
    ).toEqual(['legacy'])
    expect(
      filterMachinesByCreator(machines, vpsCreatorKey(master)).map((m) => m.id)
    ).toEqual(['automated'])
    expect(filterMachinesByCreator(machines, 'user:absent')).toEqual([])
    expect(machineCreatorLabel(local)).toBe('—')
    expect(machineCreatorLabel(machine(legacy))).toBe('未记录')
  })

  it('distinguishes accounts with a recycled username and ignores the local machine', () => {
    const options = vpsCreatorOptions(machines)
    expect(options).toHaveLength(5)
    const matching = options.filter((option) => option.name.startsWith('Alice'))
    expect(matching).toHaveLength(2)
    expect(matching[0].name).not.toEqual(matching[1].name)
  })

  it('isolates administrator list caches from the shared list and other accounts', () => {
    expect(clusterNodesQueryOptions(5000, 'alice').queryKey).not.toEqual(
      clusterNodesQueryOptions(5000).queryKey
    )
    expect(clusterNodesQueryOptions(5000, 'alice').queryKey).not.toEqual(
      clusterNodesQueryOptions(5000, 'bob').queryKey
    )
  })
})
