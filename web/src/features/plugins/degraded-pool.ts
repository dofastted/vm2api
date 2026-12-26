import type { ProxyPoolPayload } from '@/types/panel-proxy'
import type { VmProxySnap } from '@/types/panel-vm'
import { api } from '@/lib/api'
import type { ProxyScheme } from '@/features/proxies/proxy-scheme'
import {
  proxyBindLimit,
  proxyBoundIds,
  proxyHostText,
  proxyIsLocal,
  readPositive,
  sortedProxies,
} from '@/features/proxies/proxy-sort'

export type DegradedPoolEntry = {
  id: string
  /** null = 节点已从代理池删除，编号还留在名单里。 */
  proxy: VmProxySnap | null
}

export function degradedPoolIds(data: ProxyPoolPayload | undefined): string[] {
  return data?.config?.degraded_pool_ids ?? []
}

export function degradedPoolEntries(
  data: ProxyPoolPayload | undefined
): DegradedPoolEntry[] {
  const byId = new Map((data?.proxies ?? []).map((p) => [p.id, p]))
  return degradedPoolIds(data).map((id) => ({
    id,
    proxy: byId.get(id) ?? null,
  }))
}

export function poolBindLimit(data: ProxyPoolPayload | undefined): number {
  return readPositive(data?.config ?? {}, 'bind_limit', 5)
}

/** 与后端挑选条件一致：启用、探测正常、没被策略屏蔽、还有空位。 */
export function canSwitchTo(proxy: VmProxySnap | null, limit: number): boolean {
  return (
    !!proxy &&
    proxy.enabled !== false &&
    proxy.status === 'ok' &&
    !proxy.blocked_reason &&
    proxyBoundIds(proxy).length < proxyBindLimit(proxy, limit)
  )
}

/** 只比地址和名称；带冒号才比「地址:端口」。否则搜 192 会连端口、出口 IP 一起命中。 */
function matchesAddressOrLabel(proxy: VmProxySnap, query: string): boolean {
  const address = query.includes(':') ? proxyHostText(proxy) : proxy.host
  return [proxy.host, proxy.label, address].some((s) =>
    s?.toLowerCase().includes(query)
  )
}

/** 可以放进名单、又符合搜索词的节点。本地代理不能放进名单。 */
export function searchPoolChoices(
  proxies: VmProxySnap[],
  search: string
): VmProxySnap[] {
  const query = search.trim().toLowerCase()
  return sortedProxies(
    proxies.filter(
      (p) =>
        !!p.id &&
        !proxyIsLocal(p) &&
        (!query || matchesAddressOrLabel(p, query))
    ),
    'host',
    'asc'
  )
}

/** 整批勾选或取消；没列出来的节点保持原样。 */
export function setAllChecked(
  selected: ReadonlySet<string>,
  rows: VmProxySnap[],
  checked: boolean
): Set<string> {
  const next = new Set(selected)
  for (const { id } of rows) {
    if (!id) continue
    if (checked) next.add(id)
    else next.delete(id)
  }
  return next
}

export type DegradedPoolChange = { add?: string[]; remove?: string[] }

/** 勾选结果相对原名单的增减。勾选后被删掉的节点不再提交，否则接口会拒绝整次保存。 */
export function degradedPoolChange(
  initial: ReadonlySet<string>,
  selected: ReadonlySet<string>,
  proxies: VmProxySnap[]
) {
  const existing = new Set(proxies.map((p) => p.id))
  return {
    add: [...selected].filter((id) => !initial.has(id) && existing.has(id)),
    remove: [...initial].filter((id) => !selected.has(id)),
  }
}

/** 接口整体替换名单，所以先读最新名单再套用增减，不覆盖别处刚加的节点。 */
export async function changeDegradedPool({
  add = [],
  remove = [],
}: DegradedPoolChange) {
  const config = await api<ProxyPoolPayload['config']>(
    '/api/panel/proxies/config'
  )
  const ids = new Set(config?.degraded_pool_ids ?? [])
  for (const id of remove) ids.delete(id)
  for (const id of add) ids.add(id)
  return api('/api/panel/proxies/config', {
    method: 'PUT',
    body: JSON.stringify({ degraded_pool_ids: [...ids] }),
  })
}

export type DegradedPoolImport = {
  added?: number
  skipped?: number
  degraded_pool_added?: number
  /** 只有新增的节点；命中的已有节点看 matched_ids。 */
  items?: VmProxySnap[]
  /** 重复行命中的节点编号，可能有重复，也可能是本次刚新增的节点。 */
  matched_ids?: string[]
}

/**
 * 导入后要探测的节点：新增的，加上命中的已有节点里状态还不正常的。
 * 手动停用的（没有 last_error）不探测：探测通过也不会恢复启用。
 */
export function importProbeTargets(
  { items = [], matched_ids = [] }: DegradedPoolImport,
  proxies: VmProxySnap[]
): VmProxySnap[] {
  const added = new Set(items.map((p) => p.id))
  const matched = new Set(matched_ids)
  return [
    ...items,
    ...proxies.filter(
      (p) =>
        !!p.id &&
        matched.has(p.id) &&
        !added.has(p.id) &&
        p.status !== 'ok' &&
        (p.enabled !== false || !!p.last_error)
    ),
  ]
}

export function importToDegradedPool(text: string, scheme: ProxyScheme) {
  return api<DegradedPoolImport>('/api/panel/proxies/import', {
    method: 'POST',
    body: JSON.stringify({
      text,
      default_scheme: scheme,
      degraded_pool: true,
    }),
  })
}
