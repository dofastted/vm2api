import { describe, expect, it } from 'vitest'
import {
  clusterLocalQueryOptions,
  clusterNodesQueryOptions,
  dockerContainersQueryOptions,
  k8sClusterDetailQueryOptions,
  k8sClustersQueryOptions,
  slotImageJobQueryOptions,
} from './queries'
import { migrationMemoryOptions, migrationPhase } from './slot-migration'

describe('slot migration controls', () => {
  it('offers only preservation/enlargement, never shrinking', () => {
    expect(migrationMemoryOptions('2g')).toEqual([
      '2g',
      '3g',
      '4g',
      '8g',
      '16g',
    ])
    expect(migrationMemoryOptions('4g')).not.toContain('2g')
  })
  it('names rollback and transfer states explicitly', () => {
    expect(migrationPhase('copying')).toContain('校验')
    expect(migrationPhase('rolled_back')).toContain('已回滚')
    expect(migrationPhase('rollback_failed')).toContain('管理员')
  })
})

describe('cluster query polling hygiene', () => {
  it('defaults clusterNodesQueryOptions to no polling and disables background polling across cluster queries', () => {
    const defaultNodes = clusterNodesQueryOptions()
    expect(defaultNodes.refetchInterval).toBe(false)
    expect(defaultNodes.refetchIntervalInBackground).toBe(false)

    const liveNodes = clusterNodesQueryOptions(5000)
    expect(liveNodes.refetchInterval).toBe(5000)
    expect(liveNodes.refetchIntervalInBackground).toBe(false)

    expect(clusterLocalQueryOptions().refetchIntervalInBackground).toBe(false)
    expect(
      dockerContainersQueryOptions('n1', true).refetchIntervalInBackground
    ).toBe(false)
    expect(
      slotImageJobQueryOptions('n1', 'crag', true).refetchIntervalInBackground
    ).toBe(false)
    expect(k8sClustersQueryOptions().refetchInterval).toBe(false)
    expect(k8sClustersQueryOptions().refetchIntervalInBackground).toBe(false)
    expect(k8sClustersQueryOptions(15000).refetchInterval).toBe(15000)
    expect(
      k8sClusterDetailQueryOptions('k8s-1', true).refetchIntervalInBackground
    ).toBe(false)
  })
})
