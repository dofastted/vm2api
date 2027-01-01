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
    degraded_pool_ids?: string[]
    [key: string]: unknown
  }
  error?: string
}
