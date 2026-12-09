import type { VmProxySnap } from '@/types/panel-vm'
import { api } from '@/lib/api'
import { proxyIsLocal } from './proxy-sort'

export function copyableProxies(proxies: readonly VmProxySnap[]) {
  return proxies.filter((proxy) => proxy.id && !proxyIsLocal(proxy))
}

/** 完整 URI 只在复制期间存活，不放入 Query 缓存、组件状态或 DOM。 */
export async function copyProxyAddresses(proxies: readonly VmProxySnap[]) {
  const targets = copyableProxies(proxies)
  if (!targets.length) throw new Error('请先选择外部代理')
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
