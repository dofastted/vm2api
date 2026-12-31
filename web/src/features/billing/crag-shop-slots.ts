import { queryOptions } from '@tanstack/react-query'
import type { ClusterApiNode } from '@/types/panel-cluster'
import { api, isApiError, type VmKernelSwitchJob } from '@/lib/api'
import { cragSlotsInUse } from '@/features/vm/crag-runtime-counts'
import type { CragHostStatus, GeminiHostStatus } from '@/features/vm/queries'
import type { SlotsSummary } from './crag-store-view'

export type CragShopSlot =
  | {
      vm_id: string
      name: string | null
      dataplane: 'crag'
      matched: boolean
      license_code: string | null
      node_id?: string | null
      runtime_type?: 'docker' | 'kvm'
    }
  | {
      vm_id: string
      name: string | null
      dataplane: 'cli-node'
      switchable: boolean
      node_id?: string | null
      runtime_type?: 'docker' | 'kvm'
    }

export type CragShopHostUsage = {
  host_key: string
  node_id: string | null
  crag_matched: number
  crag_missing: number
  cli_node: number
}

/** 只含运行中的槽，仅管理员可读。 */
export type CragShopSlots = {
  /** null 表示未知，此时读宿主订阅的 available_seats。 */
  available_seats: number | 'unlimited' | null
  crag_matched: number
  crag_missing: number
  cli_node: number
  by_host?: CragShopHostUsage[]
  slots: CragShopSlot[]
}

export type ClusterHostUsageRow = {
  hostKey: string
  nodeId: string | null
  label: string
  cragMatched: number
  cragMissing: number
  cliNode: number
}

export function resolveHostLabel(
  nodeId: string | null | undefined,
  nodes?: readonly ClusterApiNode[]
): string {
  if (!nodeId) return '本机（主控）'
  const found = nodes?.find((node) => node.id === nodeId)
  if (found) return found.label || found.host || nodeId
  return `节点 ${nodeId}`
}

/** 整理本机（主控）与各集群节点的运行中槽位分布，主控始终排在第一位。 */
export function clusterHostUsage(
  slots?: CragShopSlots,
  nodes?: readonly ClusterApiNode[]
): ClusterHostUsageRow[] {
  const byKey = new Map<string, ClusterHostUsageRow>()
  const ensure = (nodeId: string | null) => {
    const hostKey = nodeId ?? 'local'
    let row = byKey.get(hostKey)
    if (!row) {
      row = {
        hostKey,
        nodeId,
        label: resolveHostLabel(nodeId, nodes),
        cragMatched: 0,
        cragMissing: 0,
        cliNode: 0,
      }
      byKey.set(hostKey, row)
    }
    return row
  }

  // 始终保留本机（主控），让管理员一眼看清本机与各节点各用了多少。
  ensure(null)

  if (slots?.by_host?.length) {
    for (const entry of slots.by_host) {
      const row = ensure(entry.node_id ?? null)
      row.cragMatched += entry.crag_matched
      row.cragMissing += entry.crag_missing
      row.cliNode += entry.cli_node
    }
  } else if (slots?.slots?.length) {
    for (const slot of slots.slots) {
      const row = ensure(slot.node_id ?? null)
      if (slot.dataplane === 'cli-node') row.cliNode += 1
      else if (slot.matched) row.cragMatched += 1
      else row.cragMissing += 1
    }
  }

  if (nodes?.length) {
    for (const node of nodes) {
      ensure(node.id)
    }
  }

  const local = byKey.get('local')
  const remote = [...byKey.values()]
    .filter((row) => row.hostKey !== 'local')
    .sort((a, b) => a.label.localeCompare(b.label, 'zh-CN'))
  return local ? [local, ...remote] : remote
}

export function cragShopSlotsQueryOptions() {
  return queryOptions({
    queryKey: ['panel', 'crag-shop', 'slots'] as const,
    queryFn: ({ signal }) =>
      api<CragShopSlots>('/api/panel/crag-shop/slots', {
        signal,
        cache: 'no-store',
      }),
    retry: false,
    // 旧后端没有这个接口，读不到就停，不再每 10 秒重试一次。
    refetchInterval: ({ state }) => (state.status === 'error' ? false : 10_000),
    refetchIntervalInBackground: false,
  })
}

export function freeSeats(slots?: CragShopSlots, host?: CragHostStatus) {
  return slots?.available_seats ?? host?.available_seats ?? null
}

export function cragSlotsSummary(
  host?: CragHostStatus,
  slots?: CragShopSlots
): SlotsSummary {
  const none = host?.state === 'unredeemed' || host?.state === 'expired'
  return {
    capacity: none ? 0 : (host?.slot_limit ?? null),
    running: slots
      ? slots.crag_matched + slots.crag_missing
      : cragSlotsInUse(host),
    missing: slots?.crag_missing,
    free: freeSeats(slots, host),
  }
}

export function geminiSlotsSummary(host?: GeminiHostStatus): SlotsSummary {
  return {
    capacity: host ? (host.active ? host.slot_limit : 0) : null,
    running: host?.used_slots,
    free: host?.available_slots,
  }
}

export type SwitchResult = {
  state: 'queued' | 'running' | 'done' | 'deferred' | 'failed'
  text: string
}

export function switchErrorText(error: unknown) {
  if (!isApiError(error) || error.status === 0)
    return '没有收到切换结果。请刷新后核对这个槽，不要重复提交。'
  if (error.code === 'kernel_switch_in_progress')
    return '这个槽正在切换内核，请稍后重试。'
  if (error.code === 'crag_subscription_busy')
    return '订阅正在处理另一项操作，请稍后重试。'
  return `没有切换：${error.message}`
}

/** 任务 succeeded 只表示内核换好了；deferred_start 说明槽没有启动，不能当成功。 */
export function switchJobResult(job: VmKernelSwitchJob): SwitchResult {
  if (job.status === 'running')
    return { state: 'running', text: '正在切换，槽会重启' }
  if (job.status === 'failed')
    return {
      state: 'failed',
      text: `没有切换：${job.error?.message || '服务端内核切换失败'}`,
    }
  if (job.deferred_start)
    return {
      state: 'deferred',
      text:
        job.deferred_reason === 'slot_limit_reached'
          ? '已切换但额度不足未启动（槽已停机）'
          : `已切换但未启动（槽已停机）${job.start_error ? `：${job.start_error}` : ''}`,
    }
  return { state: 'done', text: '已切换到 CRAG' }
}

export type QuotaGrant = { code_id?: string; expires_at: number; slots: number }

/** 把两种产品的额度明细整理成同一形状；不限额记为 Infinity。 */
export function quotaGrants(
  host?: CragHostStatus | GeminiHostStatus,
  now = Math.floor(Date.now() / 1000)
): QuotaGrant[] {
  if (!host) return []
  const grants = host.quota_grants?.length
    ? host.quota_grants
    : host.expires_at != null && host.slot_limit !== undefined
      ? [
          {
            expires_at: host.expires_at,
            slot_limit:
              host.slot_limit === 'unlimited' ? undefined : host.slot_limit,
          },
        ]
      : []
  return grants
    .filter((grant) => grant.expires_at > now && grant.slot_limit !== 0)
    .map((grant) => ({
      ...('code_id' in grant && grant.code_id
        ? { code_id: grant.code_id }
        : {}),
      expires_at: grant.expires_at,
      slots: grant.slot_limit ?? Infinity,
    }))
    .sort((a, b) => a.expires_at - b.expires_at)
}

/** 到期水位：每到一个到期时刻，剩余槽位降一级。 */
export function quotaLevels(grants: readonly QuotaGrant[], now: number) {
  const ends = [...new Set(grants.map((grant) => grant.expires_at))]
  return ends.map((end, index) => {
    const from = index ? ends[index - 1] : now
    return {
      from,
      end,
      slots: grants.reduce(
        (sum, grant) => sum + (grant.expires_at > from ? grant.slots : 0),
        0
      ),
    }
  })
}
