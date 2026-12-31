import type { VmProxySnap } from './panel-vm'

export type ProxyPoolRow = VmProxySnap & {
  owner_user_id?: string | null
  bound_codex_vm_ids?: string[]
  bound_claude_count?: number
  bound_codex_count?: number
}

export type ProxyPoolPayload = {
  proxies?: ProxyPoolRow[]
  totals?: Record<string, unknown>
  config?: {
    bind_limit?: number | null
    /** 降级检测的专属代理池；空 = 用整个代理池。只有管理员能看到。 */
    degraded_pool_ids?: string[]
    [key: string]: unknown
  }
  error?: string
}
