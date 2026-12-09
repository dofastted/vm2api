import type { VmProxySnap } from '@/types/panel-vm'
import { api } from '@/lib/api'
import { proxyIsLocal } from './proxy-sort'

/**
 * 复制是串行调用 reveal 接口，而面板会话按令牌桶限流（默认容量 60，且页面轮询共用同一个桶），
 * 条数过多会在后半段被 429，整次失败。上限留出余量。
 */
export const MAX_BATCH_COPY = 50

export function copyableProxies(proxies: readonly VmProxySnap[]) {
  return proxies.filter((proxy) => proxy.id && !proxyIsLocal(proxy))
}

/** 按当前列表排序取已选代理（含被筛选条件隐藏但仍选中的），顺序与列表一致。 */
export function orderedSelectedProxies(
  sorted: readonly VmProxySnap[],
  selectedIds: ReadonlySet<string>
) {
  return sorted.filter((proxy) => proxy.id && selectedIds.has(proxy.id))
}

/** 完整 URI 只在复制期间存活，不放入 Query 缓存、组件状态或 DOM。 */
export async function copyProxyAddresses(proxies: readonly VmProxySnap[]) {
  const targets = copyableProxies(proxies)
  if (!targets.length) throw new Error('请先选择外部代理')
  if (targets.length > MAX_BATCH_COPY) {
    throw new Error(`一次最多复制 ${MAX_BATCH_COPY} 条，请分批选择`)
  }
  const uris: string[] = []
  for (const proxy of targets) {
    const data = await api<{ uri?: string }>(
      `/api/panel/proxies/${encodeURIComponent(proxy.id!)}/reveal`,
      { method: 'POST' }
    )
    if (!data.uri?.trim()) throw new Error('未取到完整地址，未复制，请重试')
    uris.push(data.uri)
  }
  try {
    await navigator.clipboard.writeText(uris.join('\n'))
  } catch {
    throw new Error(
      '浏览器拒绝了剪贴板写入，请检查剪贴板权限及是否在 HTTPS 下访问'
    )
  }
  return targets.length
}
