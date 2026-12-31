import type { ProxyPoolPayload } from '@/types/panel-proxy'
import type { VmProxySnap } from '@/types/panel-vm'
import { ApiError, api, isApiError } from '@/lib/api'
import type { ProxyScheme } from '@/features/proxies/proxy-scheme'
import {
  proxyBindLimit,
  proxyBoundIds,
  proxyHostText,
  proxyIsInvalid,
  proxyIsLocal,
  proxyLabel,
  readPositive,
  sortedProxies,
} from '@/features/proxies/proxy-sort'

export type DegradedPoolEntry = {
  id: string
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

export function canSwitchTo(proxy: VmProxySnap | null, limit: number): boolean {
  return (
    !!proxy &&
    proxy.enabled !== false &&
    proxy.status === 'ok' &&
    !proxy.blocked_reason &&
    proxyBoundIds(proxy).length < proxyBindLimit(proxy, limit)
  )
}

function matchesAddressOrLabel(proxy: VmProxySnap, query: string): boolean {
  const address = query.includes(':') ? proxyHostText(proxy) : proxy.host
  return [proxy.host, proxy.label, address].some((s) =>
    s?.toLowerCase().includes(query)
  )
}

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

export function leavesNoneToAssign(
  proxies: VmProxySnap[],
  initial: ReadonlySet<string>,
  selected: ReadonlySet<string>,
  limit: number
): boolean {
  const free = proxies.filter(
    (p) =>
      !proxyIsLocal(p) &&
      !proxyIsInvalid(p) &&
      proxyBoundIds(p).length < proxyBindLimit(p, limit)
  )
  const outside = (listed: ReadonlySet<string>) =>
    free.some((p) => !listed.has(p.id || ''))
  return outside(initial) && !outside(selected)
}

export function poolErrorText(
  action: '保存名单' | '导入',
  error: Error,
  proxies: VmProxySnap[]
): string {
  if (!isApiError(error) || error.status >= 500)
    return `${action}时出错，可能已经存了一部分。请以刷新后的列表为准，核对后再试`
  return `${action}失败：${rejectedText(error, proxies)}`
}

function rejectedText(error: ApiError, proxies: VmProxySnap[]): string {
  const id = (error.details as { proxy_id?: string } | undefined)?.proxy_id
  const node = proxies.find((p) => p.id === id)
  const name = node ? proxyLabel(node) : id
  switch (error.code) {
    case 'degraded_pool_proxy_not_found':
      return `节点 ${name} 已从代理池删除，请重新选择`
    case 'degraded_pool_local_unsupported':
      return `${name} 是本地代理，不能放进名单`
    case 'invalid_degraded_pool_ids':
      return '名单格式不对，请刷新页面后重试'
    default:
      return error.message
  }
}

export async function changeDegradedPool({
  add = [],
  remove = [],
}: DegradedPoolChange) {
  const saved = await api<ProxyPoolPayload['config']>(
    '/api/panel/proxies/config',
    {
      method: 'PUT',
      body: JSON.stringify({
        degraded_pool_add: add,
        degraded_pool_remove: remove,
      }),
    }
  )
  const ids = saved?.degraded_pool_ids
  const added = add.map((id) => id.trim()).filter(Boolean)
  const removed = remove
    .map((id) => id.trim())
    .filter((id) => !added.includes(id))
  if (
    !ids ||
    added.some((id) => !ids.includes(id)) ||
    removed.some((id) => ids.includes(id))
  )
    throw new ApiError('返回的名单和这次修改不一致，请刷新页面后重试', 200)
  return saved
}

export type DegradedPoolImport = {
  added?: number
  skipped?: number
  degraded_pool_added?: number
  items?: VmProxySnap[]
  matched_ids?: string[]
}

export function importOutcome({
  added = 0,
  skipped = 0,
  degraded_pool_added = 0,
  matched_ids = [],
}: DegradedPoolImport) {
  const repeated = matched_ids.length
  const failed = Math.max(0, skipped - repeated)
  const parts = [`新增 ${added} 个节点，加入名单 ${degraded_pool_added} 个`]
  if (repeated) parts.push(`${repeated} 行重复`)
  if (failed) parts.push(`${failed} 行无法识别`)
  return {
    failed,
    done: !failed && added + degraded_pool_added > 0,
    summary: parts.join('；'),
  }
}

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
