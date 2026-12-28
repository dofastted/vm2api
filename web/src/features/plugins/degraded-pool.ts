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

/**
 * 这次保存会不会让名单外不再有可自动分配的代理节点。
 * 本地代理不算：它是机器自己的出口，不能替代代理节点。
 */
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

/**
 * 保存名单或导入出错时的提示。服务器出错或连接断开时可能已经存了一部分，
 * 只有接口明确拒绝（4xx）才能说没有保存。
 */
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

/**
 * 只提交增减，由接口套用到当前名单，不覆盖别处同时做的修改。
 * 旧版后端不认识这两个字段，会返回成功和原名单，所以要核对返回的名单。
 */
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
  // 接口会去掉编号首尾的空格和空编号；先移除再加入，两边都有的编号会留下。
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
  /** 只有新增的节点；命中的已有节点看 matched_ids。 */
  items?: VmProxySnap[]
  /** 重复行命中的节点编号，可能有重复，也可能是本次刚新增的节点。 */
  matched_ids?: string[]
}

/**
 * 导入结果。skipped 只含重复行和无法识别的行，每个重复行都在 matched_ids 里占一个，
 * 所以相减就是无法识别的行数。有这种行时不关弹窗，原文留着让人改。
 */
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
