import type { ApiEndpoint } from '@/types/panel-api-endpoints'
import type { VmPool } from '@/types/panel-keys'
import type { ModelCatalogItem } from '@/types/panel-models'
import type { SchedulerPool } from '@/types/panel-pools'

export type PolicyOption = {
  value: string
  label: string
  detail?: string
  disabled?: boolean
}

export type PoolOptionInput =
  | VmPool
  | (Pick<SchedulerPool, 'id' | 'name' | 'enabled'> &
      Partial<
        Pick<
          SchedulerPool,
          | 'pool_role'
          | 'metrics'
          | 'total_members'
          | 'healthy_members'
          | 'vm_ids'
        >
      > & {
        members?: ReadonlyArray<{ enabled?: boolean }>
      })

function poolMemberSummary(pool: PoolOptionInput): {
  total: number
  usable: number
  isLegacy: boolean
} {
  if ('members' in pool && Array.isArray(pool.members)) {
    const total = pool.members.length
    const usable = pool.members.filter((m) => m.enabled !== false).length
    return { total, usable, isLegacy: false }
  }
  if ('total_members' in pool && typeof pool.total_members === 'number') {
    const total = Math.max(0, pool.total_members)
    return { total, usable: total, isLegacy: false }
  }
  if (
    'metrics' in pool &&
    pool.metrics &&
    typeof pool.metrics.total_members === 'number'
  ) {
    const total = Math.max(0, pool.metrics.total_members)
    return { total, usable: total, isLegacy: false }
  }
  const count = Array.isArray(pool.vm_ids) ? pool.vm_ids.length : 0
  const isLegacy = !('pool_role' in pool && pool.pool_role)
  return { total: count, usable: count, isLegacy }
}

export function poolOptions(
  pools: ReadonlyArray<PoolOptionInput>
): PolicyOption[] {
  return pools
    .map((pool, index) => {
      const { total, usable, isLegacy } = poolMemberSummary(pool)
      const isDowngrade = 'pool_role' in pool && pool.pool_role === 'downgrade'
      const disabled = !pool.enabled || usable === 0
      const parts: string[] = []
      if (isDowngrade) parts.push('JEV 降级')
      if (!pool.enabled) {
        parts.push('已停用')
      } else if (usable === 0) {
        parts.push(total > 0 ? '无可用成员' : isLegacy ? '0 个槽位' : '无成员')
      } else if (!isLegacy && usable < total) {
        parts.push(`${usable}/${total} 个可用成员`)
      } else {
        parts.push(isLegacy ? `${usable} 个槽位` : `${usable} 个成员`)
      }
      const rank = disabled ? 2 : isDowngrade ? 0 : 1
      return {
        rank,
        index,
        option: {
          value: pool.id,
          label: pool.name || pool.id,
          detail: parts.join(' · '),
          disabled,
        } satisfies PolicyOption,
      }
    })
    .sort((a, b) => a.rank - b.rank || a.index - b.index)
    .map(({ option }) => option)
}

function endpointProtocol(endpoint: ApiEndpoint) {
  return (endpoint.protocol ??
    (endpoint.kind === 'openai' ? 'openai' : 'anthropic')) === 'openai'
    ? 'OpenAI'
    : 'Anthropic'
}

export function endpointOptions(endpoints: ApiEndpoint[]): PolicyOption[] {
  return endpoints.map((endpoint) => ({
    value: endpoint.id,
    label: endpoint.name || endpoint.id,
    detail: endpoint.disabled ? '已停用' : endpointProtocol(endpoint),
    disabled: endpoint.disabled,
  }))
}

export function modelOptions(
  catalog: ModelCatalogItem[],
  endpoints: ApiEndpoint[]
): PolicyOption[] {
  const options = new Map<string, PolicyOption>()
  const add = (option: PolicyOption) => {
    const key = option.value.toLowerCase()
    if (!key || options.has(key)) return
    options.set(key, option)
  }
  for (const model of catalog) {
    if (model.enabled === false || model.family === 'gpt-image') continue
    add({
      value: model.id,
      label: model.display_name || model.id,
      detail: model.owned_by,
    })
  }
  for (const endpoint of endpoints) {
    if (endpoint.disabled) continue
    const detail = `${endpoint.name || endpoint.id} · ${endpointProtocol(endpoint)}`
    for (const model of endpoint.models ?? []) {
      const alias = (model.alias || model.name).trim()
      if (!alias || model.image) continue
      add({ value: alias, label: alias, detail })
      if (endpoint.prefix?.trim()) {
        const qualified = `${endpoint.prefix.trim()}/${alias}`
        add({ value: qualified, label: qualified, detail })
      }
    }
  }
  return [...options.values()]
}
