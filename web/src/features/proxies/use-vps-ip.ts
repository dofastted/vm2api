import { useQuery } from '@tanstack/react-query'
import type { LocalProxyLabelOpts } from '@/lib/vm-status'
import { meQueryOptions } from '@/features/auth/queries'
import { clusterNodesQueryOptions } from '@/features/cluster/queries'

export function useLocalProxyLabelOpts(
  nodeId: string | null | undefined,
  revealNodeOverride?: boolean
): LocalProxyLabelOpts {
  const self = revealNodeOverride === undefined
  const me = useQuery({ ...meQueryOptions(), enabled: self, subscribed: self })
  const revealNode =
    revealNodeOverride ??
    (me.data?.role === 'admin' || me.data?.role === 'super')
  const nodes = useQuery({
    ...clusterNodesQueryOptions(),
    enabled: revealNode && !!nodeId,
  })
  if (!revealNode) return { revealNode: false }
  if (!nodeId) return { revealNode: true, nodeName: null }
  const node = nodes.data?.find((n) => n.id === nodeId)
  return {
    revealNode: true,
    nodeName: node?.label || null,
    nodeId,
  }
}
