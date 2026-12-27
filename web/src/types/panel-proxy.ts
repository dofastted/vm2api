import type { VmProxySnap } from './panel-vm'

export type ProxyPoolPayload = {
  proxies?: VmProxySnap[]
  totals?: Record<string, unknown>
  config?: {
    bind_limit_gemini?: number | null
    /** 降级检测的专属代理池；空 = 用整个代理池。只有管理员能看到。 */
    degraded_pool_ids?: string[]
    [key: string]: unknown
  }
  error?: string
}
